//! Integration tests for the official ACP SDK transport used by OpenCode.
//!
//! These tests connect `AcpRuntime` (official `agent-client-protocol` 5.9 SDK)
//! to an in-process scripted fake ACP agent over `Channel::duplex`. They cover
//! capability negotiation, streaming updates, permission/elicitation responder
//! flows, resume/list/config requests and prompt usage without launching a real
//! `opencode` process or touching the network.

#![cfg(unix)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use larkline_agent::AgentEvent;
use larkline_agent::acp::{AcpTranslator, InitializeResponseExt};
use larkline_agent::acp_sdk::{
    Agent, Channel, Client, Error as SdkError, on_receive_request, v1,
    v1::schema::{
        CreateElicitationRequest, ElicitationAcceptAction, ElicitationAction,
        ElicitationContentValue, InitializeRequest, InitializeResponse, ListSessionsRequest,
        ListSessionsResponse, LoadSessionRequest, LoadSessionResponse, NewSessionRequest,
        NewSessionResponse, PromptRequest, PromptResponse, RequestPermissionOutcome,
        RequestPermissionRequest, ResumeSessionRequest, ResumeSessionResponse,
        SelectedPermissionOutcome, SessionNotification, SetSessionConfigOptionRequest,
        SetSessionConfigOptionResponse, StopReason, Usage,
    },
};
use larkline_bridge::acp_client::{
    AcpRuntime, AcpServerRequestHandler, CancelAllRequests, prompt_response_value,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, oneshot};

async fn await_with_timeout<F: std::future::Future>(future: F, label: &str) -> F::Output {
    match tokio::time::timeout(Duration::from_secs(3), future).await {
        Ok(value) => value,
        Err(_) => panic!("timed out waiting for {label}"),
    }
}

fn fake_init_response(
    with_image: bool,
    list: bool,
    resume: bool,
    load: bool,
) -> InitializeResponse {
    let mut session_caps = serde_json::Map::new();
    if list {
        session_caps.insert("list".into(), json!({}));
    }
    if resume {
        session_caps.insert("resume".into(), json!({}));
    }
    serde_json::from_value(json!({
        "protocolVersion": 1,
        "agentCapabilities": {
            "loadSession": load,
            "promptCapabilities": {
                "image": with_image,
                "audio": false,
                "embeddedContext": true
            },
            "sessionCapabilities": Value::Object(session_caps)
        },
        "authMethods": [],
        "agentInfo": { "name": "FakeOpenCode", "version": "integration" }
    }))
    .expect("valid fake initialize response")
}

fn send_update(
    connection: &v1::ConnectionTo<Client>,
    session_id: &str,
    update: Value,
) -> Result<(), SdkError> {
    let notification: SessionNotification = serde_json::from_value(json!({
        "sessionId": session_id,
        "update": update,
    }))
    .expect("valid fake session update");
    connection.send_notification(notification)
}

fn update_text(update: &Value) -> String {
    update["params"]["update"]["content"]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[derive(Default)]
struct Observed {
    new_cwd: Option<String>,
    config: Vec<(String, String, Value)>,
    resumed: Vec<(String, String)>,
    loaded: Vec<(String, String)>,
    list_requests: Vec<Value>,
    permission_response: Option<Value>,
    elicitation_responses: Vec<Value>,
}

struct ScriptedHandler {
    permission_requests: Arc<Mutex<Vec<RequestPermissionRequest>>>,
    elicitation_requests: Arc<Mutex<Vec<CreateElicitationRequest>>>,
    permission_rx: tokio::sync::Mutex<VecDeque<oneshot::Receiver<RequestPermissionOutcome>>>,
    elicitation_rx: tokio::sync::Mutex<VecDeque<oneshot::Receiver<ElicitationAction>>>,
    permission_seen: Arc<Notify>,
    elicitation_seen: Arc<Notify>,
}

impl ScriptedHandler {
    fn new() -> Self {
        Self {
            permission_requests: Arc::new(Mutex::new(Vec::new())),
            elicitation_requests: Arc::new(Mutex::new(Vec::new())),
            permission_rx: tokio::sync::Mutex::new(VecDeque::new()),
            elicitation_rx: tokio::sync::Mutex::new(VecDeque::new()),
            permission_seen: Arc::new(Notify::new()),
            elicitation_seen: Arc::new(Notify::new()),
        }
    }
}

#[async_trait]
impl AcpServerRequestHandler for ScriptedHandler {
    async fn request_permission(
        &self,
        request: RequestPermissionRequest,
    ) -> RequestPermissionOutcome {
        self.permission_requests.lock().unwrap().push(request);
        let rx = {
            let mut queue = self.permission_rx.lock().await;
            queue.pop_front()
        };
        self.permission_seen.notify_one();
        match rx {
            Some(rx) => rx.await.unwrap_or(RequestPermissionOutcome::Cancelled),
            None => RequestPermissionOutcome::Cancelled,
        }
    }

    async fn create_elicitation(&self, request: CreateElicitationRequest) -> ElicitationAction {
        self.elicitation_requests.lock().unwrap().push(request);
        let rx = {
            let mut queue = self.elicitation_rx.lock().await;
            queue.pop_front()
        };
        self.elicitation_seen.notify_one();
        match rx {
            Some(rx) => rx.await.unwrap_or(ElicitationAction::Cancel),
            None => ElicitationAction::Cancel,
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn acp_runtime_streams_updates_resolves_interactions_and_uses_usage() {
    let (client_transport, agent_transport) = Channel::duplex();
    let observed = Arc::new(Mutex::new(Observed::default()));
    let agent_task = tokio::spawn({
        let observed = Arc::clone(&observed);
        async move {
            Agent
                .v1()
                .on_receive_request(
                    async |_req: InitializeRequest,
                           responder: v1::Responder<InitializeResponse>,
                           _cx: v1::ConnectionTo<Client>| {
                        responder.respond(fake_init_response(true, true, true, true))
                    },
                    on_receive_request!(),
                )
                .on_receive_request(
                    {
                        let observed = Arc::clone(&observed);
                        async move |request: NewSessionRequest,
                                    responder: v1::Responder<NewSessionResponse>,
                                    _cx: v1::ConnectionTo<Client>| {
                            observed.lock().unwrap().new_cwd =
                                Some(request.cwd.to_string_lossy().into_owned());
                            let response: NewSessionResponse = serde_json::from_value(json!({
                                "sessionId": "ses_1",
                                "configOptions": [{
                                    "id": "model",
                                    "name": "Model",
                                    "category": "model",
                                    "type": "select",
                                    "currentValue": "p/m1",
                                    "options": [
                                        { "value": "p/m1", "name": "Model 1" },
                                        { "value": "p/m2", "name": "Model 2" }
                                    ]
                                }]
                            }))
                            .expect("valid new session response");
                            responder.respond(response)
                        }
                    },
                    on_receive_request!(),
                )
                .on_receive_request(
                    {
                        let observed = Arc::clone(&observed);
                        async move |request: ResumeSessionRequest,
                                    responder: v1::Responder<ResumeSessionResponse>,
                                    _cx: v1::ConnectionTo<Client>| {
                            observed.lock().unwrap().resumed.push((
                                request.session_id.0.to_string(),
                                request.cwd.to_string_lossy().into_owned(),
                            ));
                            responder.respond(ResumeSessionResponse::new())
                        }
                    },
                    on_receive_request!(),
                )
                .on_receive_request(
                    {
                        let observed = Arc::clone(&observed);
                        async move |request: LoadSessionRequest,
                                    responder: v1::Responder<LoadSessionResponse>,
                                    _cx: v1::ConnectionTo<Client>| {
                            observed.lock().unwrap().loaded.push((
                                request.session_id.0.to_string(),
                                request.cwd.to_string_lossy().into_owned(),
                            ));
                            responder.respond(LoadSessionResponse::new())
                        }
                    },
                    on_receive_request!(),
                )
                .on_receive_request(
                    {
                        let observed = Arc::clone(&observed);
                        async move |request: ListSessionsRequest,
                                    responder: v1::Responder<ListSessionsResponse>,
                                    _cx: v1::ConnectionTo<Client>| {
                            observed
                                .lock()
                                .unwrap()
                                .list_requests
                                .push(serde_json::to_value(&request).unwrap_or(Value::Null));
                            let response: ListSessionsResponse = match request.cursor.as_deref() {
                                None => serde_json::from_value(json!({
                                    "sessions": [
                                        {
                                            "sessionId": "ses_parent",
                                            "cwd": "/repo",
                                            "title": "Main"
                                        },
                                        {
                                            "sessionId": "ses_child",
                                            "cwd": "/repo",
                                            "_meta": {
                                                "opencode/child-session": { "id": "child" }
                                            }
                                        }
                                    ],
                                    "nextCursor": "cursor-2"
                                }))
                                .expect("valid list page 1"),
                                Some("cursor-2") => serde_json::from_value(json!({
                                    "sessions": [{
                                        "sessionId": "ses_second",
                                        "cwd": "/repo",
                                        "title": "Second"
                                    }]
                                }))
                                .expect("valid list page 2"),
                                Some(other) => panic!("unexpected cursor {other}"),
                            };
                            responder.respond(response)
                        }
                    },
                    on_receive_request!(),
                )
                .on_receive_request(
                    {
                        let observed = Arc::clone(&observed);
                        async move |request: SetSessionConfigOptionRequest,
                                    responder: v1::Responder<SetSessionConfigOptionResponse>,
                                    _cx: v1::ConnectionTo<Client>| {
                            observed.lock().unwrap().config.push((
                                request.session_id.0.to_string(),
                                request.config_id.0.to_string(),
                                serde_json::to_value(&request.value).unwrap_or(Value::Null),
                            ));
                            responder.respond(SetSessionConfigOptionResponse::new(vec![]))
                        }
                    },
                    on_receive_request!(),
                )
                .on_receive_request(
                    {
                        let observed = Arc::clone(&observed);
                        async move |request: PromptRequest,
                                    responder: v1::Responder<PromptResponse>,
                                    cx: v1::ConnectionTo<Client>| {
                            let prompt_json =
                                serde_json::to_value(&request.prompt).unwrap_or(Value::Null);
                            let prompt_text = prompt_json
                                .as_array()
                                .and_then(|blocks| blocks.first())
                                .and_then(|block| block.get("text"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let connection = cx.clone();
                            let observed = Arc::clone(&observed);
                            cx.spawn(async move {
                                match prompt_text.as_str() {
                                    "stream" => {
                                        send_update(
                                            &connection,
                                            "ses_1",
                                            json!({
                                                "sessionUpdate": "agent_message_chunk",
                                                "content": { "type": "text", "text": "hello" }
                                            }),
                                        )?;
                                        send_update(
                                            &connection,
                                            "ses_1",
                                            json!({
                                                "sessionUpdate": "agent_thought_chunk",
                                                "content": { "type": "text", "text": "thinking" }
                                            }),
                                        )?;
                                        send_update(
                                            &connection,
                                            "ses_1",
                                            json!({
                                                "sessionUpdate": "tool_call",
                                                "toolCallId": "call_1",
                                                "title": "Edit file",
                                                "kind": "edit",
                                                "status": "pending",
                                                "rawInput": { "path": "src/main.rs" }
                                            }),
                                        )?;
                                        send_update(
                                            &connection,
                                            "ses_1",
                                            json!({
                                                "sessionUpdate": "tool_call_update",
                                                "toolCallId": "call_1",
                                                "status": "completed",
                                                "content": [{
                                                    "type": "diff",
                                                    "path": "src/main.rs",
                                                    "oldText": "old\n",
                                                    "newText": "new\n"
                                                }]
                                            }),
                                        )?;
                                        responder.respond(
                                            PromptResponse::new(StopReason::EndTurn).usage(
                                                Usage::new(150, 100, 50)
                                                    .thought_tokens(5)
                                                    .cached_read_tokens(20),
                                            ),
                                        )?;
                                    }
                                    "permission" => {
                                        send_update(
                                            &connection,
                                            "ses_1",
                                            json!({
                                                "sessionUpdate": "agent_message_chunk",
                                                "content": {
                                                    "type": "text",
                                                    "text": "before-permission"
                                                }
                                            }),
                                        )?;
                                        let request: RequestPermissionRequest =
                                            serde_json::from_value(json!({
                                                "sessionId": "ses_1",
                                                "toolCall": {
                                                    "toolCallId": "call_perm",
                                                    "title": "Run command",
                                                    "kind": "execute",
                                                    "status": "pending",
                                                    "rawInput": { "command": "ls" }
                                                },
                                                "options": [
                                                    {
                                                        "optionId": "opt_allow",
                                                        "name": "Allow once",
                                                        "kind": "allow_once"
                                                    },
                                                    {
                                                        "optionId": "opt_deny",
                                                        "name": "Reject once",
                                                        "kind": "reject_once"
                                                    }
                                                ]
                                            }))
                                            .expect("valid permission request");
                                        let pending = connection.send_request(request);
                                        send_update(
                                            &connection,
                                            "ses_1",
                                            json!({
                                                "sessionUpdate": "agent_message_chunk",
                                                "content": {
                                                    "type": "text",
                                                    "text": "while-permission-pending"
                                                }
                                            }),
                                        )?;
                                        let response = pending.block_task().await?;
                                        observed.lock().unwrap().permission_response =
                                            Some(serde_json::to_value(&response).unwrap());
                                        responder
                                            .respond(PromptResponse::new(StopReason::EndTurn))?;
                                    }
                                    "elicitation-accept"
                                    | "elicitation-decline"
                                    | "elicitation-cancel" => {
                                        send_update(
                                            &connection,
                                            "ses_1",
                                            json!({
                                                "sessionUpdate": "agent_message_chunk",
                                                "content": {
                                                    "type": "text",
                                                    "text": "before-elicitation"
                                                }
                                            }),
                                        )?;
                                        let request: CreateElicitationRequest =
                                            serde_json::from_value(json!({
                                                "sessionId": "ses_1",
                                                "toolCallId": "call_form",
                                                "mode": "form",
                                                "message": "Pick one",
                                                "requestedSchema": {
                                                    "type": "object",
                                                    "properties": {
                                                        "choice": {
                                                            "type": "string",
                                                            "title": "Choice",
                                                            "enum": ["a", "b"]
                                                        }
                                                    },
                                                    "required": ["choice"]
                                                }
                                            }))
                                            .expect("valid elicitation request");
                                        let pending = connection.send_request(request);
                                        send_update(
                                            &connection,
                                            "ses_1",
                                            json!({
                                                "sessionUpdate": "agent_message_chunk",
                                                "content": {
                                                    "type": "text",
                                                    "text": "while-elicitation-pending"
                                                }
                                            }),
                                        )?;
                                        let response = pending.block_task().await?;
                                        observed
                                            .lock()
                                            .unwrap()
                                            .elicitation_responses
                                            .push(serde_json::to_value(&response).unwrap());
                                        responder
                                            .respond(PromptResponse::new(StopReason::EndTurn))?;
                                    }
                                    other => panic!("unexpected prompt script {other}"),
                                }
                                Ok(())
                            })?;
                            Ok(())
                        }
                    },
                    on_receive_request!(),
                )
                .connect_to(agent_transport)
                .await
        }
    });

    let handler = Arc::new(ScriptedHandler::new());
    let runtime = AcpRuntime::start_transport(client_transport, handler.clone())
        .await
        .expect("connect fake ACP agent");
    let init = runtime
        .initialize_response()
        .expect("cached initialize response");
    assert_eq!(init.protocol_version, larkline_agent::acp::PROTOCOL_VERSION);
    assert!(init.supports_image());
    assert!(!init.supports_audio());
    assert!(init.supports_embedded_context());
    assert!(init.supports_load_session());
    assert!(init.supports_resume());
    assert!(init.supports_list());
    let mut updates = runtime.subscribe_session_updates();

    let new = runtime.new_session_cwd("/repo").await.expect("session/new");
    assert_eq!(new.session_id.0.as_ref(), "ses_1");
    runtime
        .set_config_option_value("ses_1", "model", "p/m2")
        .await
        .expect("set_config_option");
    runtime
        .resume_session_for("ses_1", "/repo")
        .await
        .expect("session/resume");
    runtime
        .load_session_for("ses_1", "/repo")
        .await
        .expect("session/load");
    let page1 = runtime
        .list_sessions_page(Some("/repo".into()), None)
        .await
        .expect("session/list page 1");
    assert_eq!(page1.sessions.len(), 2);
    assert_eq!(page1.next_cursor.as_deref(), Some("cursor-2"));
    let page2 = runtime
        .list_sessions_page(None, Some("cursor-2".into()))
        .await
        .expect("session/list page 2");
    assert_eq!(page2.sessions.len(), 1);
    assert_eq!(page2.sessions[0].session_id.0.as_ref(), "ses_second");

    // Prompt 1: text/thinking/tool/diff/usage streaming.
    let prompt = runtime
        .session_prompt_text("ses_1", "stream")
        .await
        .expect("stream prompt");
    assert_eq!(prompt.stop_reason, StopReason::EndTurn);
    let mut translator = AcpTranslator::for_session("ses_1");
    let mut events: Vec<AgentEvent> = Vec::new();
    for _ in 0..4 {
        let update = await_with_timeout(updates.recv(), "stream update")
            .await
            .expect("update channel closed");
        events.extend(translator.translate(&update));
    }
    let prompt_json = prompt_response_value(&prompt).expect("prompt response JSON");
    events.extend(translator.finish_prompt(&prompt_json));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Text { delta } if delta == "hello"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Thinking { delta } if delta == "thinking"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolUse { id, .. } if id == "call_1"
    )));
    let tool_output = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::ToolResult { output, .. } if output.contains("src/main.rs") => {
                Some(output.clone())
            }
            _ => None,
        })
        .expect("diff tool result event");
    assert!(tool_output.contains("new"), "{tool_output}");
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Usage {
            input_tokens: Some(100),
            output_tokens: Some(50),
            cached_input_tokens: Some(20),
            reasoning_output_tokens: Some(5),
            ..
        }
    )));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::Done { .. }))
    );

    // Prompt 2: permission request while updates continue.
    let (permission_tx, permission_rx) = oneshot::channel();
    handler.permission_rx.lock().await.push_back(permission_rx);
    let permission_prompt = tokio::spawn({
        let runtime = runtime.clone();
        async move { runtime.session_prompt_text("ses_1", "permission").await }
    });
    let before = await_with_timeout(updates.recv(), "before-permission update")
        .await
        .expect("before-permission update");
    assert_eq!(update_text(&before), "before-permission");
    await_with_timeout(handler.permission_seen.notified(), "permission handler").await;
    let while_pending = await_with_timeout(updates.recv(), "permission-pending update")
        .await
        .expect("permission-pending update");
    assert_eq!(update_text(&while_pending), "while-permission-pending");
    assert!(!permission_prompt.is_finished());
    let seen_permission = handler
        .permission_requests
        .lock()
        .unwrap()
        .first()
        .cloned()
        .expect("permission request captured");
    assert_eq!(seen_permission.session_id.0.as_ref(), "ses_1");
    assert_eq!(
        seen_permission.tool_call.tool_call_id.0.as_ref(),
        "call_perm"
    );
    assert_eq!(seen_permission.options.len(), 2);
    permission_tx
        .send(RequestPermissionOutcome::Selected(
            SelectedPermissionOutcome::new("opt_allow"),
        ))
        .expect("send permission outcome");
    let permission_result = await_with_timeout(permission_prompt, "permission prompt")
        .await
        .expect("permission prompt join")
        .expect("permission prompt response");
    assert_eq!(permission_result.stop_reason, StopReason::EndTurn);

    // Prompts 3-5: accept/decline/cancel elicitation responses.
    let cases = [
        (
            "elicitation-accept",
            ElicitationAction::Accept(ElicitationAcceptAction::new().content(BTreeMap::from([(
                "choice".to_string(),
                ElicitationContentValue::from("a"),
            )]))),
            "accept",
        ),
        ("elicitation-decline", ElicitationAction::Decline, "decline"),
        ("elicitation-cancel", ElicitationAction::Cancel, "cancel"),
    ];
    for (prompt_text, action, expected_action) in cases {
        let (tx, rx) = oneshot::channel();
        handler.elicitation_rx.lock().await.push_back(rx);
        let task = tokio::spawn({
            let runtime = runtime.clone();
            async move { runtime.session_prompt_text("ses_1", prompt_text).await }
        });
        let before = await_with_timeout(updates.recv(), "before-elicitation update")
            .await
            .expect("before-elicitation update");
        assert_eq!(update_text(&before), "before-elicitation");
        await_with_timeout(handler.elicitation_seen.notified(), "elicitation handler").await;
        let while_pending = await_with_timeout(updates.recv(), "elicitation-pending update")
            .await
            .expect("elicitation-pending update");
        assert_eq!(update_text(&while_pending), "while-elicitation-pending");
        tx.send(action).expect("send elicitation outcome");
        let result = await_with_timeout(task, "elicitation prompt")
            .await
            .expect("elicitation task join")
            .expect("elicitation prompt response");
        assert_eq!(result.stop_reason, StopReason::EndTurn);
        let responses = observed.lock().unwrap().elicitation_responses.clone();
        let response = responses.last().expect("elicitation response recorded");
        assert_eq!(response["action"], expected_action);
        if expected_action == "accept" {
            assert_eq!(response["content"]["choice"], "a");
        }
    }

    {
        let observed = observed.lock().unwrap();
        assert_eq!(observed.new_cwd.as_deref(), Some("/repo"));
        assert_eq!(observed.config.len(), 1);
        assert_eq!(observed.config[0].0, "ses_1");
        assert_eq!(observed.config[0].1, "model");
        assert!(observed.config[0].2.to_string().contains("p/m2"));
        assert_eq!(
            observed.resumed,
            vec![("ses_1".to_string(), "/repo".to_string())]
        );
        assert_eq!(
            observed.loaded,
            vec![("ses_1".to_string(), "/repo".to_string())]
        );
        assert_eq!(observed.list_requests.len(), 2);
        assert_eq!(observed.list_requests[0]["cwd"], "/repo");
        assert_eq!(observed.list_requests[1]["cursor"], "cursor-2");
        let permission = observed
            .permission_response
            .as_ref()
            .expect("permission response recorded");
        assert_eq!(permission["outcome"]["outcome"], "selected");
        assert_eq!(permission["outcome"]["optionId"], "opt_allow");
    }
    assert_eq!(handler.elicitation_requests.lock().unwrap().len(), 3);

    let exit = runtime.close().await;
    assert!(exit.graceful, "clean close: {exit}");
    let _ = await_with_timeout(agent_task, "fake agent task").await;
}

#[tokio::test(flavor = "current_thread")]
async fn acp_runtime_reports_minimal_capabilities_and_text_prompts() {
    let (client_transport, agent_transport) = Channel::duplex();
    let recorded_prompt = Arc::new(Mutex::new(None::<Value>));
    let agent_task = tokio::spawn({
        let recorded_prompt = Arc::clone(&recorded_prompt);
        async move {
            Agent
                .v1()
                .on_receive_request(
                    async |_req: InitializeRequest,
                           responder: v1::Responder<InitializeResponse>,
                           _cx: v1::ConnectionTo<Client>| {
                        responder.respond(fake_init_response(false, false, false, false))
                    },
                    on_receive_request!(),
                )
                .on_receive_request(
                    {
                        let recorded_prompt = Arc::clone(&recorded_prompt);
                        async move |request: PromptRequest,
                                    responder: v1::Responder<PromptResponse>,
                                    _cx: v1::ConnectionTo<Client>| {
                            *recorded_prompt.lock().unwrap() =
                                Some(serde_json::to_value(&request.prompt).unwrap_or(Value::Null));
                            responder.respond(PromptResponse::new(StopReason::EndTurn))
                        }
                    },
                    on_receive_request!(),
                )
                .connect_to(agent_transport)
                .await
        }
    });

    let runtime = AcpRuntime::start_transport(client_transport, Arc::new(CancelAllRequests))
        .await
        .expect("connect minimal fake ACP agent");
    let init = runtime
        .initialize_response()
        .expect("cached initialize response");
    assert!(!init.supports_image());
    assert!(!init.supports_audio());
    assert!(!init.supports_load_session());
    assert!(!init.supports_resume());
    assert!(!init.supports_list());
    let prompt = runtime
        .session_prompt_text("ses_min", "minimal prompt")
        .await
        .expect("minimal prompt");
    assert_eq!(prompt.stop_reason, StopReason::EndTurn);
    let recorded = recorded_prompt
        .lock()
        .unwrap()
        .clone()
        .expect("prompt recorded");
    assert_eq!(recorded[0]["type"], "text");
    assert_eq!(recorded[0]["text"], "minimal prompt");
    let exit = runtime.close().await;
    assert!(exit.graceful, "clean close: {exit}");
    let _ = await_with_timeout(agent_task, "minimal fake agent task").await;
}
