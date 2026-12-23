use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use larkline_kernel::domain::elicitation::parse_elicitation_form;
use larkline_kernel::domain::permission::AccessMode;
use larkline_kernel::domain::{ToolCallFields, ToolCallLocation};
use serde_json::{Value, json};

use crate::domain::card::RenderedCard;
use crate::domain::ids::MessageId;
use crate::domain::text::mask_emails;
use crate::ports::callback::CallbackTokenPort;
use crate::ports::cards::CardRenderer;
use crate::ports::platform::{PlatformError, PlatformPort, PlatformStream, StreamTarget};

const ACP_PERMISSION_PREVIEW_MAX_CHARS: usize = 600;

type LarkResult<T> = Result<T, PlatformError>;

#[derive(Debug, Clone)]
enum RecordedFrame {
    Card { message_id: String, card: Value },
    UpdateCard { message_id: String, card: Value },
}

#[derive(Clone, Default)]
struct RecordingTransport {
    frames: Arc<StdMutex<Vec<RecordedFrame>>>,
    next_id: Arc<AtomicU64>,
    send_started: Arc<tokio::sync::Notify>,
    send_gate: Arc<StdMutex<Option<Arc<tokio::sync::Notify>>>>,
    update_gate: Arc<StdMutex<Option<Arc<tokio::sync::Notify>>>>,
    update_started: Arc<tokio::sync::Notify>,
}

impl RecordingTransport {
    fn gated() -> Self {
        Self {
            send_gate: Arc::new(StdMutex::new(Some(Arc::new(tokio::sync::Notify::new())))),
            ..Self::default()
        }
    }

    fn gate(&self) -> Arc<tokio::sync::Notify> {
        lock(&self.send_gate)
            .clone()
            .expect("gated transport has a send gate")
    }

    fn next(&self, prefix: &str) -> String {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        format!("{prefix}_{id}")
    }

    fn frames(&self) -> Vec<RecordedFrame> {
        lock(&self.frames).clone()
    }

    fn card_frames(&self) -> Vec<(String, Value)> {
        self.frames()
            .into_iter()
            .filter_map(|frame| match frame {
                RecordedFrame::Card { message_id, card } => Some((message_id, card)),
                _ => None,
            })
            .collect()
    }

    fn update_frames(&self) -> Vec<(String, Value)> {
        self.frames()
            .into_iter()
            .filter_map(|frame| match frame {
                RecordedFrame::UpdateCard { message_id, card } => Some((message_id, card)),
                _ => None,
            })
            .collect()
    }
}

#[async_trait]
impl PlatformPort for RecordingTransport {
    async fn send_text(&self, _chat_id: &str, _text: String) -> LarkResult<MessageId> {
        Ok(MessageId(self.next("om_text")))
    }

    async fn send_dm_text(&self, _open_id: &str, _text: String) -> LarkResult<MessageId> {
        Ok(MessageId(self.next("om_dm")))
    }

    async fn send_markdown(&self, _chat_id: &str, _markdown: String) -> LarkResult<MessageId> {
        Ok(MessageId(self.next("om_md")))
    }

    async fn send_card(&self, _chat_id: &str, card: &RenderedCard) -> LarkResult<MessageId> {
        self.send_started.notify_one();
        let gate = lock(&self.send_gate).clone();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let id = self.next("om_card");
        lock(&self.frames).push(RecordedFrame::Card {
            message_id: id.clone(),
            card: card.as_value().clone(),
        });
        Ok(MessageId(id))
    }

    async fn reply_text(&self, _parent: &MessageId, _text: String) -> LarkResult<MessageId> {
        Ok(MessageId(self.next("om_reply_text")))
    }

    async fn reply_markdown(
        &self,
        _parent: &MessageId,
        _markdown: String,
    ) -> LarkResult<MessageId> {
        Ok(MessageId(self.next("om_reply_md")))
    }

    async fn reply_card(&self, _parent: &MessageId, card: &RenderedCard) -> LarkResult<MessageId> {
        let id = self.next("om_reply_card");
        lock(&self.frames).push(RecordedFrame::Card {
            message_id: id.clone(),
            card: card.as_value().clone(),
        });
        Ok(MessageId(id))
    }

    async fn send_card_reference(&self, _chat_id: &str, _card_id: &str) -> LarkResult<MessageId> {
        Ok(MessageId(self.next("om_ref")))
    }

    async fn reply_card_reference(
        &self,
        _parent: &MessageId,
        _card_id: &str,
    ) -> LarkResult<MessageId> {
        Ok(MessageId(self.next("om_ref_reply")))
    }

    async fn update_card_message(&self, message_id: &str, card: &RenderedCard) -> LarkResult<()> {
        let gate = lock(&self.update_gate).take();
        if gate.is_some() {
            self.update_started.notify_one();
        }
        if let Some(gate) = gate {
            gate.notified().await;
        }
        lock(&self.frames).push(RecordedFrame::UpdateCard {
            message_id: message_id.to_string(),
            card: card.as_value().clone(),
        });
        Ok(())
    }

    async fn create_card_entity(&self, _card: &RenderedCard) -> LarkResult<String> {
        Ok(self.next("card"))
    }

    async fn start_stream(
        &self,
        _target: StreamTarget<'_>,
        _card: RenderedCard,
        _element_id: &str,
    ) -> LarkResult<Box<dyn PlatformStream>> {
        unreachable!("permission cards never use streaming entities")
    }
}

/// Deterministic process-local token port for broker unit tests.
struct CallbackTokens;

impl CallbackTokens {
    fn new() -> Self {
        Self
    }
}

impl CallbackTokenPort for CallbackTokens {
    fn sign(&self, scope: &str, action: &str) -> String {
        format!("test-token|{scope}|{action}")
    }

    fn verify(&self, scope: &str, action: &str, token: &str) -> bool {
        token == self.sign(scope, action)
    }
}

struct FakeCards;

fn test_card(elements: Vec<Value>) -> RenderedCard {
    RenderedCard::from_value(json!({
        "schema": "2.0",
        "config": { "update_multi": true, "streaming_mode": false },
        "body": { "elements": elements },
    }))
    .expect("valid test card")
}

fn empty_card() -> RenderedCard {
    test_card(Vec::new())
}

fn take_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

impl CardRenderer for FakeCards {
    fn render_run_card(
        &self,
        _view: &crate::domain::presentation::RunView,
        _options: &crate::application::presentation::cards::CardRenderOptions,
    ) -> RenderedCard {
        empty_card()
    }

    fn render_conversation_card(
        &self,
        _view: &crate::domain::view_model::ConversationView,
    ) -> RenderedCard {
        empty_card()
    }

    fn acp_permission_card(&self, input: &AcpPermissionCardInput<'_>) -> RenderedCard {
        let title = mask_emails(input.tool_title.trim());
        let mut elements = vec![json!({
            "tag": "markdown",
            "content": format!("🔐 **需要授权：{}", take_chars(&title, 200)),
        })];
        if let Some(kind) = input.tool_kind.filter(|kind| !kind.trim().is_empty()) {
            elements.push(json!({ "tag": "markdown", "content": format!("工具类型：{kind}") }));
        }
        if let Some(context) = input.context.filter(|text| !text.trim().is_empty()) {
            elements.push(json!({ "tag": "markdown", "content": mask_emails(context) }));
        }
        let masked_preview = mask_emails(input.preview.trim());
        let truncated = masked_preview.chars().count() > ACP_PERMISSION_PREVIEW_MAX_CHARS;
        let preview = take_chars(&masked_preview, ACP_PERMISSION_PREVIEW_MAX_CHARS);
        if !preview.trim().is_empty() {
            elements.push(json!({ "tag": "markdown", "content": format!("```\n{preview}\n```") }));
        }
        if truncated {
            elements.push(json!({
                "tag": "markdown",
                "content": format!("预览超过 {} 字符，已截断显示。", ACP_PERMISSION_PREVIEW_MAX_CHARS),
            }));
        }
        for option in input.options {
            let Some(label) = acp_permission_option_label(option.kind, &option.name) else {
                continue;
            };
            elements.push(json!({
                "tag": "button",
                "text": { "tag": "plain_text", "content": label },
                "behaviors": [{ "type": "callback", "value": {
                    "__bridge_cb": true,
                    "action": option.action,
                    "scope": input.scope,
                    "operator": input.operator,
                    "run_id": input.run_id,
                    "request_id": input.request_id,
                    "option_index": option.option_index,
                    "token": option.token,
                } }],
            }));
        }
        elements.push(json!({
            "tag": "markdown",
            "content": format!("仅发起本次任务的人或管理员可以操作；{} 分钟内未处理将自动拒绝。", input.timeout_minutes),
        }));
        test_card(elements)
    }

    fn acp_permission_decided_card(&self, tool_title: &str, status: &str) -> RenderedCard {
        test_card(vec![
            json!({ "tag": "markdown", "content": format!("🔐 **{}**", take_chars(&mask_emails(tool_title.trim()), 200)) }),
            json!({ "tag": "markdown", "content": mask_emails(status) }),
        ])
    }

    fn acp_elicitation_card(&self, input: &AcpElicitationCardInput<'_>) -> RenderedCard {
        let mut elements = vec![json!({ "tag": "markdown", "content": "📝 **需要你的补充信息**" })];
        if !input.message.trim().is_empty() {
            elements.push(json!({ "tag": "markdown", "content": input.message.trim() }));
        }
        if let Some(context) = input.context.filter(|text| !text.trim().is_empty()) {
            elements.push(json!({ "tag": "markdown", "content": mask_emails(context) }));
        }
        if let Some(error) = input.error.filter(|text| !text.trim().is_empty()) {
            elements.push(json!({
                "tag": "markdown",
                "content": format!("⚠️ 校验失败：{}", mask_emails(error.trim())),
            }));
        }
        let callback_value = |action: &str, token: &str, action_type: &str| {
            json!({
                "__bridge_cb": true,
                "action": action,
                "action_type": action_type,
                "scope": input.scope,
                "operator": input.operator,
                "run_id": input.run_id,
                "request_id": input.request_id,
                "token": token,
            })
        };
        elements.push(json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": "提交" },
            "behaviors": [{ "type": "callback", "value": callback_value(input.submit_action, input.submit_token, "submit") }],
        }));
        elements.push(json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": "拒绝" },
            "behaviors": [{ "type": "callback", "value": callback_value(input.decline_action, input.decline_token, "decline") }],
        }));
        elements.push(json!({
            "tag": "button",
            "text": { "tag": "plain_text", "content": "取消" },
            "behaviors": [{ "type": "callback", "value": callback_value(input.cancel_action, input.cancel_token, "cancel") }],
        }));
        test_card(elements)
    }

    fn acp_elicitation_decided_card(&self, message: &str, status: &str) -> RenderedCard {
        test_card(vec![
            json!({ "tag": "markdown", "content": "📝 **信息收集已处理**" }),
            json!({ "tag": "markdown", "content": mask_emails(message.trim()) }),
            json!({ "tag": "markdown", "content": mask_emails(status.trim()) }),
        ])
    }

    fn approval_card(
        &self,
        _input: &crate::application::presentation::cards::ApprovalCardInput<'_>,
    ) -> RenderedCard {
        empty_card()
    }

    fn approval_decided_card(&self, _tool_name: &str, _status: &str) -> RenderedCard {
        empty_card()
    }

    fn question_card(
        &self,
        _input: &crate::application::presentation::cards::QuestionCardInput<'_>,
    ) -> RenderedCard {
        empty_card()
    }

    fn question_hybrid_card(
        &self,
        _input: &crate::application::presentation::cards::QuestionHybridCardInput<'_>,
    ) -> RenderedCard {
        empty_card()
    }

    fn question_text_card(
        &self,
        _input: &crate::application::presentation::cards::QuestionTextCardInput<'_>,
    ) -> RenderedCard {
        empty_card()
    }

    fn question_decided_card(&self, _status: &str, _answers: &[(String, String)]) -> RenderedCard {
        empty_card()
    }

    fn new_session_step1_card(
        &self,
        _input: &crate::application::presentation::cards::NewSessionStep1CardInput<'_>,
    ) -> RenderedCard {
        empty_card()
    }

    fn new_session_step2_card(
        &self,
        _input: &crate::application::presentation::cards::NewSessionStep2CardInput<'_>,
    ) -> RenderedCard {
        empty_card()
    }

    fn new_session_error_card(
        &self,
        _input: &crate::application::presentation::cards::NewSessionErrorCardInput<'_>,
    ) -> RenderedCard {
        empty_card()
    }

    fn new_session_created_card(
        &self,
        _input: &crate::application::presentation::cards::NewSessionSummaryCardInput<'_>,
    ) -> RenderedCard {
        empty_card()
    }

    fn new_session_committed_error_card(
        &self,
        _input: &crate::application::presentation::cards::NewSessionSummaryCardInput<'_>,
        _error: &str,
    ) -> RenderedCard {
        empty_card()
    }

    fn new_session_welcome_card(
        &self,
        _input: &crate::application::presentation::cards::NewSessionSummaryCardInput<'_>,
    ) -> RenderedCard {
        empty_card()
    }

    fn new_session_cancelled_card(&self, _message: &str) -> RenderedCard {
        empty_card()
    }
}

struct FixedAdmin(bool);

#[async_trait]
impl AcpAdminChecker for FixedAdmin {
    async fn is_admin(&self, _sender_id: &str) -> bool {
        self.0
    }
}

fn ctx(access: AccessMode) -> AcpRunContext {
    AcpRunContext {
        scope: "oc_chat".to_string(),
        chat_id: "oc_chat".to_string(),
        source_message_id: Some("om_source".to_string()),
        run_id: 42,
        operator: "ou_user".to_string(),
        agent_name: "OpenCode".to_string(),
        cwd: PathBuf::from("/work/repo"),
        reply_in_thread: false,
        access,
    }
}

fn tool_call(kind: Option<&str>, title: &str, raw: Value, locations: &[&str]) -> ToolCallUpdate {
    let kind = kind.map(|kind| serde_json::from_value(json!(kind)).expect("tool kind fixture"));
    let locations = if locations.is_empty() {
        None
    } else {
        Some(
            locations
                .iter()
                .map(|path| ToolCallLocation {
                    path: PathBuf::from(path),
                })
                .collect(),
        )
    };
    ToolCallUpdate {
        tool_call_id: "call_1".to_string(),
        fields: ToolCallFields {
            title: Some(title.to_string()),
            name: None,
            kind,
            raw_input: (!raw.is_null()).then_some(raw),
            locations,
            content: None,
        },
    }
}

fn options(pairs: &[(&str, &str, &str)]) -> Vec<PermissionOption> {
    pairs
        .iter()
        .map(|(id, name, kind)| PermissionOption {
            option_id: id.to_string(),
            name: name.to_string(),
            kind: serde_json::from_value(json!(kind)).expect("permission option kind fixture"),
        })
        .collect()
}

fn all_options() -> Vec<PermissionOption> {
    options(&[
        ("opt_allow_once", "Allow once", "allow_once"),
        ("opt_allow_always", "Allow always", "allow_always"),
        ("opt_reject_once", "Reject once", "reject_once"),
        ("opt_reject_always", "Reject always", "reject_always"),
    ])
}

fn request(
    request_id: &str,
    tool: ToolCallUpdate,
    opts: Vec<PermissionOption>,
) -> PermissionRequest {
    PermissionRequest {
        request_id: request_id.to_string(),
        session_id: "ses_1".to_string(),
        tool_call: tool,
        options: opts,
    }
}

fn card_context(chat_id: &str, message_id: &str) -> CardActionContext {
    CardActionContext {
        url: None,
        preview_token: None,
        open_message_id: Some(message_id.to_string()),
        open_chat_id: Some(chat_id.to_string()),
        raw: Value::Null,
    }
}

fn card_buttons(card: &Value) -> Vec<Value> {
    card["body"]["elements"]
        .as_array()
        .expect("card elements")
        .iter()
        .filter(|element| element["tag"] == "button")
        .map(|element| element["behaviors"][0]["value"].clone())
        .collect()
}

fn card_labels(card: &Value) -> Vec<String> {
    card["body"]["elements"]
        .as_array()
        .expect("card elements")
        .iter()
        .filter(|element| element["tag"] == "button")
        .map(|element| {
            element["text"]["content"]
                .as_str()
                .expect("button label")
                .to_string()
        })
        .collect()
}

fn card_text(card: &Value) -> String {
    card["body"]["elements"]
        .as_array()
        .expect("card elements")
        .iter()
        .filter_map(|element| element["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn selected_option_id(outcome: &PermissionOutcome) -> String {
    match outcome {
        PermissionOutcome::Selected { option_id } => option_id.clone(),
        PermissionOutcome::Cancelled => "cancelled".to_string(),
    }
}

async fn wait_for_card(transport: &RecordingTransport) -> (String, Value) {
    for _ in 0..500 {
        if let Some(card) = transport.card_frames().pop() {
            return card;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("permission card was not sent");
}

async fn wait_for_update(transport: &RecordingTransport) -> (String, Value) {
    for _ in 0..500 {
        if let Some(update) = transport.update_frames().pop() {
            return update;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("decided permission card was not updated");
}

fn start_request(
    broker: &Arc<AcpInteractions>,
    ctx: &AcpRunContext,
    request: PermissionRequest,
) -> tokio::task::JoinHandle<PermissionOutcome> {
    let broker = Arc::clone(broker);
    let ctx = ctx.clone();
    tokio::spawn(async move { broker.handle_permission_request(&ctx, request).await })
}

#[test]
fn policy_matrix_full_read_only_workspace_headless() {
    let allow_pairs = [
        ("allow", "Allow", "allow_once"),
        ("always", "Always", "allow_always"),
    ];
    let opts_allow = options(&allow_pairs);
    let reject_pairs = [
        ("reject_once_weird", "Reject", "reject_once"),
        ("reject_always_weird", "Reject always", "reject_always"),
    ];
    let opts_reject = options(&reject_pairs);
    let opts_both = all_options();
    let cwd = Path::new("/work/repo");
    let inside = tool_call(
        Some("edit"),
        "Edit file",
        json!({"path": "src/lib.rs"}),
        &["/work/repo/src/lib.rs"],
    );
    let outside = tool_call(
        Some("edit"),
        "Edit file",
        json!({"path": "/other/lib.rs"}),
        &["/other/lib.rs"],
    );
    let escape = tool_call(
        Some("edit"),
        "Edit file",
        json!({"path": "../secret"}),
        &["/work/repo/../secret"],
    );
    let execute = tool_call(
        Some("execute"),
        "Run tests",
        json!({"command": "cargo test"}),
        &["/work/repo"],
    );

    // full: every category auto-allows by option kind, preferring allow_once.
    for kind in [
        Some("read"),
        Some("edit"),
        Some("execute"),
        Some("delete"),
        Some("move"),
        None,
    ] {
        let tool = tool_call(kind, "Tool", json!({"command": "ls"}), &["/work/repo"]);
        let decision = select_permission_decision(AccessMode::Full, cwd, &tool, &opts_both, false);
        assert!(matches!(
            decision,
            PermissionPolicyDecision::Selected {
                option_index: 0,
                kind: PermissionOptionKind::AllowOnce,
                ..
            }
        ));
    }
    // Without an allow-once option, an always option is never auto-selected:
    // it requires explicit approval instead of silently granting a session grant.
    let always_only = options(&[("id_always", "Allow always", "allow_always")]);
    assert_eq!(
        select_permission_decision(AccessMode::Full, cwd, &execute, &always_only, false),
        PermissionPolicyDecision::RequiresApproval {
            reason: "allow-always requires explicit approval when allow-once is unavailable",
        }
    );
    assert!(matches!(
        select_permission_decision(AccessMode::Full, cwd, &execute, &opts_reject, false),
        PermissionPolicyDecision::Cancelled { .. }
    ));

    // read-only: read/search/think/fetch allow; edit/execute/delete/move/unknown reject.
    for kind in ["read", "search", "think", "fetch"] {
        let tool = tool_call(Some(kind), "Read", json!({"path": "x"}), &["/work/repo/x"]);
        assert!(matches!(
            select_permission_decision(AccessMode::ReadOnly, cwd, &tool, &opts_both, false),
            PermissionPolicyDecision::Selected {
                option_index: 0,
                kind: PermissionOptionKind::AllowOnce,
                ..
            }
        ));
    }
    for kind in [
        Some("edit"),
        Some("execute"),
        Some("delete"),
        Some("move"),
        None,
    ] {
        let tool = tool_call(
            kind,
            "Danger",
            json!({"command": "rm -rf x"}),
            &["/work/repo/x"],
        );
        let decision =
            select_permission_decision(AccessMode::ReadOnly, cwd, &tool, &opts_both, false);
        assert!(
            matches!(
                decision,
                PermissionPolicyDecision::Selected {
                    option_index: 2,
                    kind: PermissionOptionKind::RejectOnce,
                    ..
                }
            ),
            "{kind:?}: {decision:?}"
        );
        let headless_decision =
            select_permission_decision(AccessMode::ReadOnly, cwd, &tool, &opts_both, true);
        assert_eq!(headless_decision, decision);
    }
    assert!(matches!(
        select_permission_decision(AccessMode::ReadOnly, cwd, &outside, &opts_reject, false),
        PermissionPolicyDecision::Selected {
            option_index: 0,
            kind: PermissionOptionKind::RejectOnce,
            ..
        }
    ));
    assert!(matches!(
        select_permission_decision(AccessMode::ReadOnly, cwd, &outside, &opts_allow, false),
        PermissionPolicyDecision::Cancelled { .. }
    ));

    // workspace: read allowed; edit inside cwd allowed; everything risky needs approval.
    let read = tool_call(
        Some("read"),
        "Read",
        json!({"path": "README.md"}),
        &["/work/repo/README.md"],
    );
    assert!(matches!(
        select_permission_decision(AccessMode::Workspace, cwd, &read, &opts_both, false),
        PermissionPolicyDecision::Selected {
            option_index: 0,
            ..
        }
    ));
    let relative_edit = tool_call(Some("edit"), "Edit", json!({}), &["src/lib.rs"]);
    for tool in [&inside, &relative_edit] {
        assert!(matches!(
            select_permission_decision(AccessMode::Workspace, cwd, tool, &opts_both, false),
            PermissionPolicyDecision::Selected {
                option_index: 0,
                ..
            }
        ));
    }
    for tool in [&outside, &escape, &execute] {
        assert!(matches!(
            select_permission_decision(AccessMode::Workspace, cwd, tool, &opts_both, false),
            PermissionPolicyDecision::RequiresApproval { .. }
        ));
        // headless follows the base policy but auto-rejects approval cases.
        assert!(matches!(
            select_permission_decision(AccessMode::Workspace, cwd, tool, &opts_both, true),
            PermissionPolicyDecision::Selected {
                option_index: 2,
                kind: PermissionOptionKind::RejectOnce,
                reason: "headless: approval required; auto-rejected",
            }
        ));
        assert!(matches!(
            select_permission_decision(AccessMode::Workspace, cwd, tool, &opts_allow, true),
            PermissionPolicyDecision::Cancelled { .. }
        ));
    }
    let no_locations_edit = tool_call(Some("edit"), "Edit", json!({}), &[]);
    assert!(matches!(
        select_permission_decision(
            AccessMode::Workspace,
            cwd,
            &no_locations_edit,
            &opts_both,
            false
        ),
        PermissionPolicyDecision::RequiresApproval { .. }
    ));
    for kind in [Some("delete"), Some("move"), None] {
        let tool = tool_call(kind, "Risky", json!({}), &["/work/repo/x"]);
        assert!(matches!(
            select_permission_decision(AccessMode::Workspace, cwd, &tool, &opts_both, false),
            PermissionPolicyDecision::RequiresApproval { .. }
        ));
    }

    // headless does not block safe workspace operations.
    assert!(matches!(
        select_permission_decision(AccessMode::Workspace, cwd, &inside, &opts_both, true),
        PermissionPolicyDecision::Selected {
            option_index: 0,
            ..
        }
    ));
    assert!(matches!(
        select_permission_decision(AccessMode::Workspace, cwd, &read, &opts_both, true),
        PermissionPolicyDecision::Selected {
            option_index: 0,
            ..
        }
    ));
}

#[test]
fn option_selection_uses_kind_not_hardcoded_ids() {
    let opts = options(&[
        ("zzz_reject", "Nope", "reject_once"),
        ("aaa_always", "Sure always", "allow_always"),
        ("mmm_once", "Sure once", "allow_once"),
    ]);
    let tool = tool_call(Some("read"), "Read", json!({}), &["/work/repo/x"]);
    let decision = select_permission_decision(
        AccessMode::Full,
        Path::new("/work/repo"),
        &tool,
        &opts,
        false,
    );
    match outcome_for_decision(decision, &request("req-policy", tool.clone(), opts.clone())) {
        PermissionOutcome::Selected { option_id } => {
            assert_eq!(option_id, "mmm_once");
        }
        other => panic!("expected selection, got {other:?}"),
    }
    match outcome_for_decision(
        PermissionPolicyDecision::Selected {
            option_index: 0,
            kind: PermissionOptionKind::RejectOnce,
            reason: "test",
        },
        &request("req-policy", tool, opts),
    ) {
        PermissionOutcome::Selected { option_id } => {
            assert_eq!(option_id, "zzz_reject");
        }
        other => panic!("expected selection, got {other:?}"),
    }
}

#[tokio::test]
async fn callback_allow_deny_always_variants_resolve_original_option_ids() {
    let expected = [
        (0, "opt_allow_once", "已允许"),
        (1, "opt_allow_always", "已允许"),
        (2, "opt_reject_once", "已拒绝"),
        (3, "opt_reject_always", "已拒绝"),
    ];
    for (index, option_id, status_part) in expected {
        let transport = RecordingTransport::default();
        let tokens = Arc::new(CallbackTokens::new());
        let broker = Arc::new(AcpInteractions::new(
            Arc::new(transport.clone()),
            Arc::new(FakeCards),
            tokens,
            Duration::from_secs(5),
        ));
        let ctx = ctx(AccessMode::Workspace);
        let tool = tool_call(
            Some("execute"),
            "Run command",
            json!({"command": "echo hi"}),
            &["/work/repo"],
        );
        let task = start_request(&broker, &ctx, request("req-1", tool, all_options()));
        let (message_id, card) = wait_for_card(&transport).await;
        assert_eq!(
            card_labels(&card),
            vec!["允许一次", "始终允许", "拒绝", "始终拒绝"]
        );
        let buttons = card_buttons(&card);
        let value = buttons[index].clone();
        assert_eq!(value["__bridge_cb"], true);
        assert_eq!(value["option_index"], index as u64);
        let action_name = value["action"].as_str().unwrap().to_string();
        let context = card_context("oc_chat", &message_id);
        let status = broker
            .resolve_permission_callback(
                &action_name,
                value.as_object().unwrap(),
                Some(&context),
                "ou_user",
                &FixedAdmin(false),
            )
            .await;
        assert_eq!(status.as_deref(), Some("已处理。"));
        let outcome = task.await.expect("handler task");
        assert_eq!(selected_option_id(&outcome), option_id);
        let (update_id, update) = wait_for_update(&transport).await;
        assert_eq!(update_id, message_id);
        assert!(card_buttons(&update).is_empty());
        let text = card_text(&update);
        assert!(text.contains(status_part), "{text}");
        assert!(text.contains("ou_user"), "{text}");
        assert!(text.contains("时间："), "{text}");
    }
}

#[tokio::test]
async fn auto_policy_does_not_send_card() {
    let transport = RecordingTransport::default();
    let tokens = Arc::new(CallbackTokens::new());
    let broker = AcpInteractions::new(
        Arc::new(transport.clone()),
        Arc::new(FakeCards),
        tokens,
        Duration::from_secs(5),
    );
    let tool = tool_call(
        Some("execute"),
        "Run command",
        json!({"command": "echo hi"}),
        &["/work/repo"],
    );
    let full_ctx = ctx(AccessMode::Full);
    let outcome = broker
        .handle_permission_request(&full_ctx, request("req-full", tool.clone(), all_options()))
        .await;
    assert_eq!(selected_option_id(&outcome), "opt_allow_once");
    let read_ctx = ctx(AccessMode::ReadOnly);
    let outcome = broker
        .handle_permission_request(&read_ctx, request("req-ro", tool, all_options()))
        .await;
    assert_eq!(selected_option_id(&outcome), "opt_reject_once");
    assert!(transport.frames().is_empty());
}

#[tokio::test]
async fn unauthorized_click_is_denied_without_resolving_and_admin_is_allowed() {
    let transport = RecordingTransport::default();
    let tokens = Arc::new(CallbackTokens::new());
    let broker = Arc::new(AcpInteractions::new(
        Arc::new(transport.clone()),
        Arc::new(FakeCards),
        tokens,
        Duration::from_secs(5),
    ));
    let ctx = ctx(AccessMode::Workspace);
    let tool = tool_call(
        Some("execute"),
        "Run",
        json!({"command": "ls"}),
        &["/work/repo"],
    );
    let mut task = start_request(&broker, &ctx, request("req-auth", tool, all_options()));
    let (message_id, card) = wait_for_card(&transport).await;
    let value = card_buttons(&card)[0].clone();
    let action_name = value["action"].as_str().unwrap().to_string();
    let context = card_context("oc_chat", &message_id);
    let denied = broker
        .resolve_permission_callback(
            &action_name,
            value.as_object().unwrap(),
            Some(&context),
            "ou_stranger",
            &FixedAdmin(false),
        )
        .await;
    assert!(
        denied.as_deref().unwrap().contains("只有发起"),
        "{denied:?}"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!task.is_finished(), "unauthorized click must not resolve");
    assert_eq!(
        broker.interaction_state("oc_chat", 42, "req-auth"),
        Some(InteractionState::Pending)
    );
    assert!(transport.update_frames().is_empty());

    let allowed = broker
        .resolve_permission_callback(
            &action_name,
            value.as_object().unwrap(),
            Some(&context),
            "ou_admin",
            &FixedAdmin(true),
        )
        .await;
    assert_eq!(allowed.as_deref(), Some("已处理。"));
    let outcome = (&mut task).await.expect("handler task");
    assert_eq!(selected_option_id(&outcome), "opt_allow_once");
    let (_, update) = wait_for_update(&transport).await;
    assert!(card_text(&update).contains("ou_admin"));
}

#[tokio::test]
async fn duplicate_click_returns_handled_and_does_not_respond_twice() {
    let transport = RecordingTransport::default();
    let tokens = Arc::new(CallbackTokens::new());
    let broker = Arc::new(AcpInteractions::new(
        Arc::new(transport.clone()),
        Arc::new(FakeCards),
        tokens,
        Duration::from_secs(5),
    ));
    let ctx = ctx(AccessMode::Workspace);
    let tool = tool_call(
        Some("execute"),
        "Run",
        json!({"command": "ls"}),
        &["/work/repo"],
    );
    let task = start_request(&broker, &ctx, request("req-dup", tool, all_options()));
    let (message_id, card) = wait_for_card(&transport).await;
    let value = card_buttons(&card)[0].clone();
    let action_name = value["action"].as_str().unwrap().to_string();
    let context = card_context("oc_chat", &message_id);
    let first = broker
        .resolve_permission_callback(
            &action_name,
            value.as_object().unwrap(),
            Some(&context),
            "ou_user",
            &FixedAdmin(false),
        )
        .await;
    assert_eq!(first.as_deref(), Some("已处理。"));
    let second = broker
        .resolve_permission_callback(
            &action_name,
            value.as_object().unwrap(),
            Some(&context),
            "ou_user",
            &FixedAdmin(false),
        )
        .await;
    assert_eq!(second.as_deref(), Some("该授权请求已处理。"));
    let outcome = task.await.expect("handler task");
    assert_eq!(selected_option_id(&outcome), "opt_allow_once");
    assert_eq!(transport.update_frames().len(), 1);
}

#[tokio::test]
async fn expired_tampered_index_and_foreign_chat_clicks_are_rejected() {
    let transport = RecordingTransport::default();
    let tokens = Arc::new(CallbackTokens::new());
    let token_port: Arc<dyn crate::ports::callback::CallbackTokenPort> = tokens.clone();
    let broker = Arc::new(AcpInteractions::new(
        Arc::new(transport.clone()),
        Arc::new(FakeCards),
        token_port,
        Duration::from_secs(5),
    ));

    // Missing pending request: validly signed token still expires.
    let scope = "oc_chat";
    let operator = "ou_user";
    let missing_action = acp_permission_action(42, "req-missing", 0, operator);
    let missing_token = tokens.sign(scope, &missing_action);
    let missing = json!({
        "action": missing_action,
        "scope": scope,
        "operator": operator,
        "run_id": 42,
        "request_id": "req-missing",
        "option_index": 0,
        "token": missing_token,
    });
    let status = broker
        .resolve_permission_callback(
            missing["action"].as_str().unwrap(),
            missing.as_object().unwrap(),
            Some(&card_context("oc_chat", "om_card")),
            operator,
            &FixedAdmin(false),
        )
        .await;
    assert_eq!(status.as_deref(), Some("该授权请求已失效。"));

    let ctx = ctx(AccessMode::Workspace);
    let tool = tool_call(
        Some("execute"),
        "Run",
        json!({"command": "ls"}),
        &["/work/repo"],
    );
    let task = start_request(&broker, &ctx, request("req-sec", tool, all_options()));
    let (message_id, card) = wait_for_card(&transport).await;
    let value = card_buttons(&card)[0].clone();
    let action_name = value["action"].as_str().unwrap().to_string();

    // Tampering with option_index without re-signing fails the action rebuild.
    let mut tampered = value.as_object().unwrap().clone();
    tampered.insert("option_index".into(), json!(1));
    let status = broker
        .resolve_permission_callback(
            &action_name,
            &tampered,
            Some(&card_context("oc_chat", &message_id)),
            operator,
            &FixedAdmin(false),
        )
        .await;
    assert_eq!(status.as_deref(), Some("操作已失效，请重新发起。"));

    // A validly signed but out-of-range index is also rejected.
    let out_of_range_action = acp_permission_action(42, "req-sec", 99, operator);
    let out_of_range_token = tokens.sign(scope, &out_of_range_action);
    let out_of_range = json!({
        "action": out_of_range_action,
        "scope": scope,
        "operator": operator,
        "run_id": 42,
        "request_id": "req-sec",
        "option_index": 99,
        "token": out_of_range_token,
    });
    let status = broker
        .resolve_permission_callback(
            out_of_range["action"].as_str().unwrap(),
            out_of_range.as_object().unwrap(),
            Some(&card_context("oc_chat", &message_id)),
            operator,
            &FixedAdmin(false),
        )
        .await;
    assert_eq!(status.as_deref(), Some("操作已失效，请重新发起。"));

    // Card forwarded to another chat (or missing carrier context) is rejected.
    let stolen_chat = card_context("oc_other", &message_id);
    for context in [Some(&stolen_chat), None] {
        let status = broker
            .resolve_permission_callback(
                &action_name,
                value.as_object().unwrap(),
                context,
                operator,
                &FixedAdmin(false),
            )
            .await;
        assert_eq!(status.as_deref(), Some("操作已失效，请重新发起。"));
    }
    assert_eq!(
        broker.interaction_state("oc_chat", 42, "req-sec"),
        Some(InteractionState::Pending)
    );

    // The legitimate click still resolves after all rejected attempts.
    let status = broker
        .resolve_permission_callback(
            &action_name,
            value.as_object().unwrap(),
            Some(&card_context("oc_chat", &message_id)),
            operator,
            &FixedAdmin(false),
        )
        .await;
    assert_eq!(status.as_deref(), Some("已处理。"));
    let outcome = task.await.expect("handler task");
    assert_eq!(selected_option_id(&outcome), "opt_allow_once");
}

#[tokio::test]
async fn timeout_auto_rejects_or_cancels_and_updates_card() {
    let transport = RecordingTransport::default();
    let tokens = Arc::new(CallbackTokens::new());
    let broker = AcpInteractions::new(
        Arc::new(transport.clone()),
        Arc::new(FakeCards),
        tokens,
        Duration::from_millis(30),
    );
    let ctx = ctx(AccessMode::Workspace);
    let tool = tool_call(
        Some("execute"),
        "Run",
        json!({"command": "ls"}),
        &["/work/repo"],
    );
    let outcome = broker
        .handle_permission_request(&ctx, request("req-timeout", tool.clone(), all_options()))
        .await;
    assert_eq!(selected_option_id(&outcome), "opt_reject_once");
    let (_, update) = wait_for_update(&transport).await;
    assert!(card_buttons(&update).is_empty());
    let text = card_text(&update);
    assert!(text.contains("超时自动拒绝"), "{text}");
    assert_eq!(
        broker.interaction_state("oc_chat", 42, "req-timeout"),
        Some(InteractionState::Resolved)
    );

    let outcome = broker
        .handle_permission_request(
            &ctx,
            request(
                "req-timeout-cancel",
                tool,
                options(&[("allow", "Allow", "allow_once")]),
            ),
        )
        .await;
    assert!(matches!(outcome, PermissionOutcome::Cancelled));
    let (_, update) = transport.update_frames().pop().expect("second update");
    assert!(card_text(&update).contains("超时已取消"));
}

#[tokio::test]
async fn cancel_run_invalidates_pending_card_and_blocks_late_clicks() {
    let transport = RecordingTransport::default();
    let tokens = Arc::new(CallbackTokens::new());
    let broker = Arc::new(AcpInteractions::new(
        Arc::new(transport.clone()),
        Arc::new(FakeCards),
        tokens,
        Duration::from_secs(5),
    ));
    let ctx = ctx(AccessMode::Workspace);
    let tool = tool_call(
        Some("execute"),
        "Run",
        json!({"command": "ls"}),
        &["/work/repo"],
    );
    let task = start_request(&broker, &ctx, request("req-cancel", tool, all_options()));
    let (message_id, card) = wait_for_card(&transport).await;
    let value = card_buttons(&card)[0].clone();
    let action_name = value["action"].as_str().unwrap().to_string();
    broker.cancel_run(&ctx).await;
    let outcome = task.await.expect("handler task");
    assert!(matches!(outcome, PermissionOutcome::Cancelled));
    let (_, update) = wait_for_update(&transport).await;
    let text = card_text(&update);
    assert!(text.contains("已失效"), "{text}");
    assert!(card_buttons(&update).is_empty());
    let status = broker
        .resolve_permission_callback(
            &action_name,
            value.as_object().unwrap(),
            Some(&card_context("oc_chat", &message_id)),
            "ou_user",
            &FixedAdmin(false),
        )
        .await;
    assert_eq!(status.as_deref(), Some("该授权请求已处理。"));
    assert_eq!(transport.update_frames().len(), 1);
    assert_eq!(broker.pending_count(), 0);

    // A request arriving after the run was cancelled is cancelled immediately.
    let tool = tool_call(
        Some("execute"),
        "Run",
        json!({"command": "ls"}),
        &["/work/repo"],
    );
    let outcome = broker
        .handle_permission_request(&ctx, request("req-after-cancel", tool, all_options()))
        .await;
    assert!(matches!(outcome, PermissionOutcome::Cancelled));
    assert_eq!(transport.card_frames().len(), 1);
}

#[tokio::test]
async fn card_masks_emails_and_truncates_long_preview() {
    let transport = RecordingTransport::default();
    let tokens = Arc::new(CallbackTokens::new());
    let broker = Arc::new(AcpInteractions::new(
        Arc::new(transport.clone()),
        Arc::new(FakeCards),
        tokens,
        Duration::from_secs(300),
    ));
    let ctx = ctx(AccessMode::Workspace);
    let long = format!(
        "echo {} alice@example.com",
        "x".repeat(ACP_PERMISSION_PREVIEW_MAX_CHARS + 50)
    );
    let tool = tool_call(
        Some("execute"),
        "Run",
        json!({"command": long}),
        &["/work/repo"],
    );
    let task = start_request(&broker, &ctx, request("req-mask", tool, all_options()));
    let (_, card) = wait_for_card(&transport).await;
    let text = card_text(&card);
    assert!(!text.contains("alice@example.com"), "{text}");
    assert!(text.contains("已截断显示"), "{text}");
    assert!(text.contains("工具类型：execute"), "{text}");
    assert!(text.contains("OpenCode · /work/repo"), "{text}");
    task.abort();
    let _ = task.await;
}

#[tokio::test]
async fn dropping_broker_cancels_pending_waiter_and_invalidates_card() {
    let transport = RecordingTransport::default();
    let tokens = Arc::new(CallbackTokens::new());
    let broker = Arc::new(AcpInteractions::new(
        Arc::new(transport.clone()),
        Arc::new(FakeCards),
        tokens,
        Duration::from_secs(5),
    ));
    let ctx = ctx(AccessMode::Workspace);
    let tool = tool_call(
        Some("execute"),
        "Run",
        json!({"command": "ls"}),
        &["/work/repo"],
    );
    let (tx, mut rx) = oneshot::channel();
    let key = InteractionKey::for_ctx(&ctx, "req-drop");
    lock(&broker.pending).insert(
        key,
        PendingPermission {
            ctx,
            request: request("req-drop", tool, all_options()),
            state: InteractionState::Pending,
            waiter: Some(tx),
            card_message_id: Some("om_drop".to_string()),
            resolved_at: None,
            resolved_summary: None,
            card_lock: Arc::new(tokio::sync::Mutex::new(())),
        },
    );
    drop(broker);
    assert!(matches!(rx.try_recv(), Ok(PermissionOutcome::Cancelled)));
    let (message_id, update) = wait_for_update(&transport).await;
    assert_eq!(message_id, "om_drop");
    assert!(card_text(&update).contains("已失效"));
}

fn elicitation_request(request_id: &str, message: &str, schema: Value) -> ElicitationRequest {
    ElicitationRequest {
        request_id: request_id.to_string(),
        session_id: "ses_1".to_string(),
        tool_call_id: Some("call_1".to_string()),
        message: message.to_string(),
        requested_schema: schema,
        raw_requested_schema: None,
    }
}

fn form_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": { "type": "string", "title": "Name", "description": "Your name" },
            "pick": {
                "type": "string",
                "title": "Pick",
                "enum": ["a", "b"],
                "description": "Choose one"
            },
            "pick_custom": { "type": "string", "title": "Other pick" },
            "count": { "type": "integer", "title": "Count", "minimum": 1 },
            "ratio": { "type": "number", "title": "Ratio" },
            "flag": { "type": "boolean", "title": "Flag" },
            "note": { "type": "string", "title": "Note" }
        },
        "required": ["pick", "count"]
    })
}

fn start_elicitation(
    broker: &Arc<AcpInteractions>,
    ctx: &AcpRunContext,
    request: ElicitationRequest,
) -> tokio::task::JoinHandle<ElicitationOutcome> {
    let broker = Arc::clone(broker);
    let ctx = ctx.clone();
    tokio::spawn(async move { broker.handle_elicitation_request(&ctx, request).await })
}

fn find_button_value(value: &Value, action_type: &str) -> Option<Value> {
    match value {
        Value::Object(map) => {
            if let Some(behaviors) = map.get("behaviors").and_then(Value::as_array) {
                for behavior in behaviors {
                    if let Some(payload) = behavior.get("value")
                        && payload.get("action_type").and_then(Value::as_str) == Some(action_type)
                    {
                        return Some(payload.clone());
                    }
                }
            }
            map.values()
                .find_map(|child| find_button_value(child, action_type))
        }
        Value::Array(items) => items
            .iter()
            .find_map(|child| find_button_value(child, action_type)),
        _ => None,
    }
}

fn elicitation_button(card: &Value, action_type: &str) -> Value {
    find_button_value(card, action_type).expect("elicitation button value")
}

async fn click_elicitation(
    broker: &Arc<AcpInteractions>,
    card: &Value,
    message_id: &str,
    action_type: &str,
    form_value: Option<Value>,
    clicker: &str,
    admin: bool,
) -> Option<String> {
    let value = elicitation_button(card, action_type);
    let action_name = value["action"].as_str().expect("action name").to_string();
    let context = card_context("oc_chat", message_id);
    broker
        .resolve_elicitation_callback(
            &action_name,
            value.as_object().expect("action payload"),
            form_value.as_ref(),
            Some(&context),
            clicker,
            &FixedAdmin(admin),
        )
        .await
}

#[tokio::test]
async fn elicitation_accept_validates_merges_custom_and_sanitizes_result_card() {
    let transport = RecordingTransport::default();
    let tokens = Arc::new(CallbackTokens::new());
    let broker = Arc::new(AcpInteractions::new(
        Arc::new(transport.clone()),
        Arc::new(FakeCards),
        tokens,
        Duration::from_secs(30),
    ));
    let ctx = ctx(AccessMode::Workspace);
    let task = start_elicitation(
        &broker,
        &ctx,
        elicitation_request("req-form", "Please fill in the form", form_schema()),
    );
    let (message_id, card) = wait_for_card(&transport).await;
    let submit = elicitation_button(&card, "submit");
    assert_eq!(submit["__bridge_cb"], true);
    assert_eq!(submit["run_id"], 42);
    assert_eq!(submit["request_id"], "req-form");
    assert_eq!(submit["operator"], "ou_user");
    assert_eq!(
        submit["action"],
        acp_elicitation_action("submit", 42, "req-form", "ou_user")
    );
    assert!(card_text(&card).contains("Please fill in the form"));

    let status = click_elicitation(
        &broker,
        &card,
        &message_id,
        "submit",
        Some(json!({
            "pick": "a",
            "pick_custom": "TOPSECRET-CUSTOM",
            "count": "3",
            "ratio": "1.5",
            "flag": "true",
            "name": "",
            "note": "private-note-body"
        })),
        "ou_user",
        false,
    )
    .await;
    assert_eq!(status.as_deref(), Some("已提交。"));
    let outcome = task.await.expect("handler task");
    let content = match &outcome {
        ElicitationOutcome::Accept { content } => content,
        other => panic!("expected accept, got {other:?}"),
    };
    assert_eq!(
        content.get("pick"),
        Some(&ElicitationContentValue::String("TOPSECRET-CUSTOM".into()))
    );
    assert!(!content.contains_key("pick_custom"));
    assert_eq!(
        content.get("count"),
        Some(&ElicitationContentValue::Integer(3))
    );
    assert_eq!(
        content.get("ratio"),
        Some(&ElicitationContentValue::Number("1.5".to_string()))
    );
    assert_eq!(
        content.get("flag"),
        Some(&ElicitationContentValue::Boolean(true))
    );
    assert!(
        !content.contains_key("name"),
        "empty optional input stays omitted"
    );
    assert_eq!(
        content.get("note"),
        Some(&ElicitationContentValue::String("private-note-body".into()))
    );

    let (update_id, update) = wait_for_update(&transport).await;
    assert_eq!(update_id, message_id);
    assert!(find_button_value(&update, "submit").is_none());
    let text = card_text(&update);
    assert!(text.contains("已提交"), "{text}");
    assert!(text.contains("ou_user"), "{text}");
    assert!(text.contains("时间："), "{text}");
    assert!(!text.contains("TOPSECRET-CUSTOM"), "{text}");
    assert!(!text.contains("private-note-body"), "{text}");
    assert_eq!(
        broker.interaction_state("oc_chat", 42, "req-form"),
        Some(InteractionState::Resolved)
    );
    assert_eq!(broker.pending_count(), 0);
}

#[tokio::test]
async fn elicitation_validation_error_keeps_pending_and_updates_card() {
    let transport = RecordingTransport::default();
    let tokens = Arc::new(CallbackTokens::new());
    let broker = Arc::new(AcpInteractions::new(
        Arc::new(transport.clone()),
        Arc::new(FakeCards),
        tokens,
        Duration::from_secs(30),
    ));
    let ctx = ctx(AccessMode::Workspace);
    let schema = json!({
        "type": "object",
        "properties": {
            "name": { "type": "string", "title": "Name" },
            "pick": { "type": "string", "title": "Pick", "enum": ["a", "b"] },
            "count": { "type": "integer", "title": "Count", "minimum": 1 },
            "flag": { "type": "boolean", "title": "Flag" }
        },
        "required": ["name", "pick", "count", "flag"]
    });
    let task = start_elicitation(
        &broker,
        &ctx,
        elicitation_request("req-invalid", "Fill form", schema),
    );
    let (message_id, card) = wait_for_card(&transport).await;
    let toast = click_elicitation(
        &broker,
        &card,
        &message_id,
        "submit",
        Some(json!({
            "count": "0",
            "flag": "maybe",
            "pick": "zzz"
        })),
        "ou_user",
        false,
    )
    .await
    .expect("validation toast");
    assert!(toast.contains("校验失败"), "{toast}");
    assert!(
        !task.is_finished(),
        "invalid submission must not resolve ACP"
    );
    assert_eq!(
        broker.interaction_state("oc_chat", 42, "req-invalid"),
        Some(InteractionState::Pending)
    );
    let (update_id, error_card) = wait_for_update(&transport).await;
    assert_eq!(update_id, message_id);
    let text = card_text(&error_card);
    assert!(text.contains("校验失败"), "{text}");
    assert!(text.contains("此项为必填"), "{text}");
    assert!(text.contains("小于允许的最小值"), "{text}");
    assert!(text.contains("必须是布尔值"), "{text}");
    assert!(text.contains("不是有效选项"), "{text}");
    assert!(find_button_value(&error_card, "submit").is_some());

    // The error card carries freshly signed callbacks and can be resubmitted.
    let status = click_elicitation(
        &broker,
        &error_card,
        &message_id,
        "submit",
        Some(json!({
            "name": "Ada",
            "pick": "b",
            "count": "2",
            "flag": "false"
        })),
        "ou_user",
        false,
    )
    .await;
    assert_eq!(status.as_deref(), Some("已提交。"));
    let outcome = task.await.expect("handler task");
    let content = match &outcome {
        ElicitationOutcome::Accept { content } => content,
        other => panic!("expected accept, got {other:?}"),
    };
    assert_eq!(
        content.get("name"),
        Some(&ElicitationContentValue::String("Ada".into()))
    );
    assert_eq!(
        content.get("pick"),
        Some(&ElicitationContentValue::String("b".into()))
    );
    assert_eq!(
        content.get("count"),
        Some(&ElicitationContentValue::Integer(2))
    );
    assert_eq!(
        content.get("flag"),
        Some(&ElicitationContentValue::Boolean(false))
    );
}

#[tokio::test]
async fn elicitation_decline_cancel_and_timeout_outcomes_update_card() {
    let scenarios = [
        ("decline", false, "已拒绝"),
        ("cancel", false, "已取消"),
        ("timeout", true, "超时已取消"),
    ];
    for (action_type, is_timeout, expected_text) in scenarios {
        let transport = RecordingTransport::default();
        let tokens = Arc::new(CallbackTokens::new());
        let timeout = if is_timeout {
            Duration::from_millis(30)
        } else {
            Duration::from_secs(30)
        };
        let broker = Arc::new(AcpInteractions::new(
            Arc::new(transport.clone()),
            Arc::new(FakeCards),
            tokens,
            timeout,
        ));
        let ctx = ctx(AccessMode::Workspace);
        let task = start_elicitation(
            &broker,
            &ctx,
            elicitation_request("req-outcome", "Fill form", form_schema()),
        );
        let (message_id, card) = wait_for_card(&transport).await;
        if !is_timeout {
            let status = click_elicitation(
                &broker,
                &card,
                &message_id,
                action_type,
                None,
                "ou_user",
                false,
            )
            .await;
            assert!(status.is_some());
        }
        let outcome = if is_timeout {
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .expect("timeout task")
                .expect("join")
        } else {
            task.await.expect("join")
        };
        match (action_type, &outcome) {
            ("decline", ElicitationOutcome::Decline) => {}
            ("cancel", ElicitationOutcome::Cancel) => {}
            ("timeout", ElicitationOutcome::Cancel) => {}
            other => panic!("unexpected outcome: {other:?}"),
        }
        let (_, update) = wait_for_update(&transport).await;
        let text = card_text(&update);
        assert!(text.contains(expected_text), "{action_type}: {text}");
        assert!(find_button_value(&update, "submit").is_none());
    }
}

#[tokio::test]
async fn elicitation_duplicate_unauthorized_admin_and_tampered_callbacks() {
    let transport = RecordingTransport::default();
    let tokens = Arc::new(CallbackTokens::new());
    let broker = Arc::new(AcpInteractions::new(
        Arc::new(transport.clone()),
        Arc::new(FakeCards),
        tokens,
        Duration::from_secs(30),
    ));
    let ctx = ctx(AccessMode::Workspace);
    let mut task = start_elicitation(
        &broker,
        &ctx,
        elicitation_request("req-auth", "Fill form", form_schema()),
    );
    let (message_id, card) = wait_for_card(&transport).await;
    let submit = elicitation_button(&card, "submit");
    let action_name = submit["action"].as_str().unwrap().to_string();
    let context = card_context("oc_chat", &message_id);

    let denied = broker
        .resolve_elicitation_callback(
            &action_name,
            submit.as_object().unwrap(),
            Some(&json!({})),
            Some(&context),
            "ou_stranger",
            &FixedAdmin(false),
        )
        .await;
    assert!(
        denied.as_deref().unwrap().contains("只有发起"),
        "{denied:?}"
    );
    assert!(!task.is_finished());
    assert!(transport.update_frames().is_empty());

    let foreign = broker
        .resolve_elicitation_callback(
            &action_name,
            submit.as_object().unwrap(),
            Some(&json!({})),
            Some(&card_context("oc_other", &message_id)),
            "ou_user",
            &FixedAdmin(false),
        )
        .await;
    assert!(foreign.as_deref().unwrap().contains("失效"), "{foreign:?}");

    let mut tampered = submit.as_object().unwrap().clone();
    tampered.insert("token".into(), json!("bad-token"));
    let bad_token = broker
        .resolve_elicitation_callback(
            &action_name,
            &tampered,
            Some(&json!({})),
            Some(&context),
            "ou_user",
            &FixedAdmin(false),
        )
        .await;
    assert!(
        bad_token.as_deref().unwrap().contains("失效"),
        "{bad_token:?}"
    );

    let mut swapped_action = submit.as_object().unwrap().clone();
    swapped_action.insert("action_type".into(), json!("decline"));
    let swapped = broker
        .resolve_elicitation_callback(
            &action_name,
            &swapped_action,
            Some(&json!({})),
            Some(&context),
            "ou_user",
            &FixedAdmin(false),
        )
        .await;
    assert!(swapped.as_deref().unwrap().contains("失效"), "{swapped:?}");
    assert!(!task.is_finished());

    let allowed = broker
        .resolve_elicitation_callback(
            &action_name,
            submit.as_object().unwrap(),
            Some(&json!({
                "pick": "b",
                "count": "1"
            })),
            Some(&context),
            "ou_admin",
            &FixedAdmin(true),
        )
        .await;
    assert_eq!(allowed.as_deref(), Some("已提交。"));
    let outcome = (&mut task).await.expect("handler task");
    assert!(matches!(outcome, ElicitationOutcome::Accept { .. }));
    let (_, update) = wait_for_update(&transport).await;
    assert!(card_text(&update).contains("ou_admin"));

    let duplicate = broker
        .resolve_elicitation_callback(
            &action_name,
            submit.as_object().unwrap(),
            Some(&json!({ "pick": "a", "count": "2" })),
            Some(&context),
            "ou_user",
            &FixedAdmin(false),
        )
        .await;
    assert_eq!(duplicate.as_deref(), Some("该表单请求已处理。"));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(transport.update_frames().len(), 1);
}

#[tokio::test]
async fn elicitation_cancel_run_unsupported_schema_and_drop_cleanup() {
    let transport = RecordingTransport::default();
    let tokens = Arc::new(CallbackTokens::new());
    let broker = Arc::new(AcpInteractions::new(
        Arc::new(transport.clone()),
        Arc::new(FakeCards),
        tokens,
        Duration::from_secs(30),
    ));
    let ctx = ctx(AccessMode::Workspace);

    let unsupported_schema = json!({
        "type": "object",
        "properties": {}
    });
    let outcome = broker
        .handle_elicitation_request(
            &ctx,
            elicitation_request("req-unsupported", "Fill form", unsupported_schema),
        )
        .await;
    assert!(matches!(outcome, ElicitationOutcome::Cancel));
    assert!(transport.card_frames().is_empty());

    let mut task = start_elicitation(
        &broker,
        &ctx,
        elicitation_request("req-cleanup", "Fill form", form_schema()),
    );
    let (message_id, card) = wait_for_card(&transport).await;
    broker.cancel_run(&ctx).await;
    let outcome = (&mut task).await.expect("cancelled task");
    assert!(matches!(outcome, ElicitationOutcome::Cancel));
    let (_, update) = wait_for_update(&transport).await;
    assert!(card_text(&update).contains("已失效"));
    let late = click_elicitation(
        &broker,
        &card,
        &message_id,
        "submit",
        Some(json!({ "pick": "a", "count": "1" })),
        "ou_user",
        false,
    )
    .await;
    assert_eq!(late.as_deref(), Some("该表单请求已处理。"));

    let ctx_drop = AcpRunContext {
        scope: "oc_drop".to_string(),
        chat_id: "oc_drop".to_string(),
        run_id: 7,
        ..ctx.clone()
    };
    let transport_drop = RecordingTransport::default();
    let broker_drop = AcpInteractions::new(
        Arc::new(transport_drop.clone()),
        Arc::new(FakeCards),
        Arc::new(CallbackTokens::new()),
        Duration::from_secs(30),
    );
    let drop_request = elicitation_request("req-drop-form", "Fill form", form_schema());
    let drop_form = drop_request.parse_form().unwrap();
    let (tx, mut rx) = oneshot::channel();
    lock(&broker_drop.pending_elicitations).insert(
        InteractionKey::for_ctx(&ctx_drop, "req-drop-form"),
        PendingElicitation {
            ctx: ctx_drop.clone(),
            request: drop_request,
            form: drop_form,
            state: InteractionState::Pending,
            waiter: Some(tx),
            card_message_id: Some("om_drop_form".to_string()),
            resolved_at: None,
            resolved_summary: None,
            card_lock: Arc::new(tokio::sync::Mutex::new(())),
        },
    );
    drop(broker_drop);
    assert!(matches!(rx.try_recv(), Ok(ElicitationOutcome::Cancel)));
    let (drop_message_id, drop_update) = wait_for_update(&transport_drop).await;
    assert_eq!(drop_message_id, "om_drop_form");
    assert!(card_text(&drop_update).contains("已失效"));
}

#[tokio::test]
async fn late_permission_requests_after_cancel_are_cancelled_even_when_policy_would_allow() {
    let cases = [
        (
            AccessMode::Full,
            tool_call(
                Some("execute"),
                "Run",
                json!({"command": "ls"}),
                &["/work/repo"],
            ),
            "full",
        ),
        (
            AccessMode::ReadOnly,
            tool_call(
                Some("read"),
                "Read",
                json!({"path": "x"}),
                &["/work/repo/x"],
            ),
            "read-only",
        ),
        (
            AccessMode::Workspace,
            tool_call(
                Some("read"),
                "Read",
                json!({"path": "x"}),
                &["/work/repo/x"],
            ),
            "workspace-read",
        ),
        (
            AccessMode::Workspace,
            tool_call(
                Some("edit"),
                "Edit",
                json!({"path": "src/lib.rs"}),
                &["/work/repo/src/lib.rs"],
            ),
            "workspace-edit",
        ),
    ];
    for (access, tool, label) in cases {
        let transport = RecordingTransport::default();
        let broker = AcpInteractions::new(
            Arc::new(transport.clone()),
            Arc::new(FakeCards),
            Arc::new(CallbackTokens::new()),
            Duration::from_secs(5),
        );
        let ctx = ctx(access);
        broker.cancel_run(&ctx).await;
        let outcome = broker
            .handle_permission_request(&ctx, request("req-late", tool, all_options()))
            .await;
        assert!(
            matches!(outcome, PermissionOutcome::Cancelled),
            "{label}: late request must be cancelled, got {outcome:?}"
        );
        assert!(
            transport.card_frames().is_empty(),
            "{label}: late request must not send an approval card"
        );
    }
}

#[tokio::test]
async fn cancel_during_in_flight_card_send_invalidates_the_delivered_card() {
    let transport = RecordingTransport::gated();
    let gate = transport.gate();
    let broker = Arc::new(AcpInteractions::new(
        Arc::new(transport.clone()),
        Arc::new(FakeCards),
        Arc::new(CallbackTokens::new()),
        Duration::from_secs(5),
    ));
    let ctx = ctx(AccessMode::Workspace);
    let tool = tool_call(
        Some("execute"),
        "Run",
        json!({"command": "ls"}),
        &["/work/repo"],
    );
    let task = start_request(&broker, &ctx, request("req-send-race", tool, all_options()));
    tokio::time::timeout(Duration::from_secs(2), transport.send_started.notified())
        .await
        .expect("send_card should have started");
    broker.cancel_run(&ctx).await;
    assert_eq!(
        broker.interaction_state("oc_chat", 42, "req-send-race"),
        Some(InteractionState::Resolved)
    );
    gate.notify_one();
    let outcome = task.await.expect("handler task");
    assert!(matches!(outcome, PermissionOutcome::Cancelled));
    let (card_message_id, _) = wait_for_card(&transport).await;
    let (update_id, update) = wait_for_update(&transport).await;
    assert_eq!(update_id, card_message_id);
    assert!(card_buttons(&update).is_empty());
    assert!(card_text(&update).contains("已失效"));
}

#[cfg(unix)]
#[test]
fn workspace_edit_rejects_symlink_escape_and_empty_paths() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let outside = dir.path().join("outside");
    let src = workspace.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let outside_file = outside.join("secret.txt");
    std::fs::write(&outside_file, "secret").unwrap();
    let inside_file = src.join("lib.rs");
    std::fs::write(&inside_file, "fn main() {}").unwrap();
    let link_dir = workspace.join("link_dir");
    std::os::unix::fs::symlink(&outside, &link_dir).unwrap();
    let link_file = workspace.join("link_file");
    std::os::unix::fs::symlink(&outside_file, &link_file).unwrap();

    let decision_for = |path: &str| {
        let tool = tool_call(Some("edit"), "Edit", json!({}), &[path]);
        select_permission_decision(
            AccessMode::Workspace,
            &workspace,
            &tool,
            &all_options(),
            false,
        )
    };
    let inside = inside_file.to_string_lossy().into_owned();
    assert!(matches!(
        decision_for(&inside),
        PermissionPolicyDecision::Selected {
            option_index: 0,
            ..
        }
    ));
    let outside_via_dir = link_dir.join("new.txt");
    let outside_via_file = link_file.to_string_lossy().into_owned();
    for path in [
        outside_via_dir.to_string_lossy().into_owned(),
        outside_via_file,
        String::new(),
        ".".to_string(),
        "../outside/secret.txt".to_string(),
    ] {
        let decision = decision_for(&path);
        assert!(
            matches!(decision, PermissionPolicyDecision::RequiresApproval { .. }),
            "path {path:?} must require approval, got {decision:?}"
        );
    }
}

#[tokio::test]
async fn malformed_permission_payload_returns_invalid_toast() {
    let transport = RecordingTransport::default();
    let broker = AcpInteractions::new(
        Arc::new(transport),
        Arc::new(FakeCards),
        Arc::new(CallbackTokens::new()),
        Duration::from_secs(5),
    );
    let value = json!({
        "action": "acp_permission:0:42:req:ou_user",
        "scope": "oc_chat",
    });
    let status = broker
        .resolve_permission_callback(
            "acp_permission:0:42:req:ou_user",
            value.as_object().unwrap(),
            Some(&card_context("oc_chat", "om_missing")),
            "ou_user",
            &FixedAdmin(false),
        )
        .await;
    assert_eq!(status.as_deref(), Some("操作已失效，请重新发起。"));
}

#[tokio::test]
async fn malformed_elicitation_payload_returns_invalid_toast() {
    let broker = AcpInteractions::new(
        Arc::new(RecordingTransport::default()),
        Arc::new(FakeCards),
        Arc::new(CallbackTokens::new()),
        Duration::from_secs(5),
    );
    let status = broker
        .resolve_elicitation_callback(
            "acp_elicitation:submit",
            &serde_json::Map::new(),
            None,
            None,
            "ou_user",
            &FixedAdmin(false),
        )
        .await;
    assert_eq!(status.as_deref(), Some("操作已失效，请重新发起。"));
}

#[test]
fn integer_submission_rejects_floats_and_out_of_range_values() {
    use larkline_kernel::domain::elicitation::FieldErrorKind;

    let schema = json!({
        "type": "object",
        "properties": {
            "count": { "type": "integer", "title": "Count", "minimum": 1 }
        },
        "required": ["count"]
    });
    let form = parse_elicitation_form(&schema).unwrap();
    for bad in ["3.0", "1e2", "2.5", "9223372036854775808", "not-a-number"] {
        let submitted = normalize_elicitation_submission(&form, Some(&json!({ "count": bad })));
        let errors = validate_elicitation(&form, &submitted).unwrap_err();
        assert_eq!(errors[0].field, "count", "{bad}");
        assert_eq!(errors[0].kind, FieldErrorKind::Type, "{bad}");
    }
    let submitted = normalize_elicitation_submission(&form, Some(&json!({ "count": "3" })));
    let accepted = validate_elicitation(&form, &submitted).unwrap();
    let content = elicitation_content_from_value(&form, accepted).unwrap();
    assert_eq!(
        content.get("count"),
        Some(&ElicitationContentValue::Integer(3))
    );
    // Tampered callbacks supplying JSON floats for an integer field are
    // rejected instead of being coerced into a Number.
    let errors = validate_elicitation(&form, &json!({ "count": 3.0 })).unwrap_err();
    assert_eq!(errors[0].kind, FieldErrorKind::Type);
}

#[tokio::test]
async fn validation_error_card_cannot_overwrite_concurrent_decided_card() {
    let transport = RecordingTransport::default();
    let gate = Arc::new(tokio::sync::Notify::new());
    *lock(&transport.update_gate) = Some(Arc::clone(&gate));
    let broker = Arc::new(AcpInteractions::new(
        Arc::new(transport.clone()),
        Arc::new(FakeCards),
        Arc::new(CallbackTokens::new()),
        Duration::from_secs(30),
    ));
    let ctx = ctx(AccessMode::Workspace);
    let task = start_elicitation(
        &broker,
        &ctx,
        elicitation_request("req-error-race", "Fill form", form_schema()),
    );
    let (message_id, card) = wait_for_card(&transport).await;

    // The invalid submission starts the error-card update and blocks in
    // the transport while holding the per-interaction card lock.
    let invalid = {
        let broker = Arc::clone(&broker);
        let card = card.clone();
        let message_id = message_id.clone();
        tokio::spawn(async move {
            click_elicitation(
                &broker,
                &card,
                &message_id,
                "submit",
                Some(json!({ "pick": "zzz", "count": "0" })),
                "ou_user",
                false,
            )
            .await
        })
    };
    transport.update_started.notified().await;

    let valid = {
        let broker = Arc::clone(&broker);
        let card = card.clone();
        let message_id = message_id.clone();
        tokio::spawn(async move {
            click_elicitation(
                &broker,
                &card,
                &message_id,
                "submit",
                Some(json!({
                    "pick": "a",
                    "count": "2",
                    "flag": "true"
                })),
                "ou_user",
                false,
            )
            .await
        })
    };
    // Give the valid submit time to finish (old behavior) or block on the
    // per-interaction card lock (fixed behavior).
    tokio::time::sleep(Duration::from_millis(25)).await;
    gate.notify_one();

    let invalid_status = invalid.await.expect("invalid click task");
    assert!(
        invalid_status
            .as_deref()
            .is_some_and(|toast| toast.contains("校验失败")),
        "{invalid_status:?}"
    );
    let valid_status = valid.await.expect("valid click task");
    assert_eq!(valid_status.as_deref(), Some("已提交。"));
    let outcome = task.await.expect("elicitation handler task");
    assert!(matches!(outcome, ElicitationOutcome::Accept { .. }));

    let updates = transport.update_frames();
    let (_, last) = updates.last().expect("card update frames");
    assert!(
        card_buttons(last).is_empty(),
        "final card must be the decided result card without live controls"
    );
    assert!(card_text(last).contains("已提交"), "{}", card_text(last));
}
