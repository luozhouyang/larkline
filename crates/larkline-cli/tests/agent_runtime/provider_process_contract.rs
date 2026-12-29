//! Process-level provider contract tests.
//!
//! These tests exercise the real `DriverAgentRuntime -> DriverRegistry ->
//! AgentDriver -> child process` path with scripted provider executables. They
//! intentionally avoid injecting `FakeAgentDriver` so argument construction,
//! framing, stream translation and control-channel round-trips are all covered.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use larkline_agent::{DriverAgentRuntime, RecordingEventSink};
use larkline_contract::ports::agent::AgentRuntime;
use larkline_contract::ports::agent_driver::{
    DriverContext, ResumeSessionRequest, SendMessageRequest,
};
use larkline_core::agent_runtime::AgentRuntimeManager;
use larkline_core::agent_runtime::ManagedAgentRuntime;
use larkline_kernel::config::{AgentsConfig, ProfileConfig, ProviderConfig, ProviderId};
use larkline_kernel::domain::agent_event::{AgentEvent, ContentBlock};
use larkline_kernel::domain::interaction::{PermissionDecision, QuestionAnswer, QuestionResponse};
use larkline_kernel::domain::permission::{AccessMode, RunPermissions};
use larkline_kernel::domain::{
    AgentSessionRecordId, ConversationScopeId, ProfileId, SessionId, TurnId, WorkspaceId,
};

fn script_binary(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).expect("write script");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn profile_for(
    enabled: &[ProviderId],
    providers: Option<BTreeMap<ProviderId, ProviderConfig>>,
) -> ProfileConfig {
    ProfileConfig {
        agents: Some(AgentsConfig {
            enabled: Some(enabled.to_vec()),
            providers,
            ..AgentsConfig::default()
        }),
        ..ProfileConfig::default()
    }
}

fn native_omp_profile() -> ProfileConfig {
    profile_for(
        &[ProviderId::new("omp")],
        Some(BTreeMap::from([(
            ProviderId::new("omp"),
            ProviderConfig {
                transport: Some("native_stdio".into()),
                ..ProviderConfig::default()
            },
        )])),
    )
}

fn context(session: &str, cwd: &Path) -> DriverContext {
    DriverContext {
        profile_id: ProfileId::from("profile"),
        conversation_id: ConversationScopeId::from("conversation"),
        session_id: SessionId::from(session),
        workspace_id: WorkspaceId::from("workspace"),
        cwd: cwd.to_path_buf(),
        display_locale: larkline_i18n::DisplayLocale::default(),
    }
}

fn permissions_workspace() -> RunPermissions {
    RunPermissions {
        default_access: AccessMode::Workspace,
        max_access: AccessMode::Workspace,
        claude_permission_mode: None,
    }
}

fn runtime_with(
    profile: ProfileConfig,
    binaries: impl IntoIterator<Item = (ProviderId, PathBuf)>,
) -> ManagedAgentRuntime {
    ManagedAgentRuntime::new(
        Arc::new(DriverAgentRuntime::with_default_registry(
            profile,
            binaries.into_iter().collect(),
        )),
        AgentRuntimeManager::new(),
    )
}

fn send_request(turn: &str, text: &str) -> SendMessageRequest {
    SendMessageRequest {
        turn_id: TurnId::from(turn),
        message_id: None,
        idempotency_key: format!("key-{turn}"),
        content: vec![ContentBlock::text(text)],
    }
}

async fn wait_for_event(
    sink: &RecordingEventSink,
    description: &str,
    predicate: impl Fn(&AgentEvent) -> bool,
) -> larkline_kernel::domain::AgentEventEnvelope {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(envelope) = sink
            .events()
            .into_iter()
            .find(|event| predicate(&event.event))
        {
            return envelope;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "timed out waiting for {description}; events: {:?}",
                sink.events()
                    .into_iter()
                    .map(|e| e.event)
                    .collect::<Vec<_>>()
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn claude_process_contract_roundtrips_permissions_questions_and_resume() {
    let temp = tempfile::tempdir().unwrap();
    let args_log = temp.path().join("claude-args.log");
    let perm_log = temp.path().join("perm-response.json");
    let question_log = temp.path().join("question-response.json");
    let marker = temp.path().join("first-turn");
    let script = r#"#!/bin/sh
printf '%s\n' "$@" >> __ARGS_LOG__
IFS= read -r user_message
if [ ! -f __MARKER__ ]; then
  : > __MARKER__
  printf '%s\n' '{"type":"system","subtype":"init","session_id":"sess-claude-1","cwd":"/work","model":"fake"}'
  printf '%s\n' '{"type":"control_request","request_id":"perm-1","request":{"subtype":"can_use_tool","tool_name":"Bash","display_name":"Run shell","input":{"command":"echo hi"},"permission_suggestions":[]}}'
  IFS= read -r perm_response
  printf '%s\n' "$perm_response" > __PERM_LOG__
  printf '%s\n' '{"type":"control_request","request_id":"q-1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","requires_user_interaction":true,"input":{"questions":[{"question":"Pick","header":"H","options":[{"label":"A"}]}]}}}'
  IFS= read -r question_response
  printf '%s\n' "$question_response" > __QUESTION_LOG__
  printf '%s\n' '{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"first answer"}]}}'
  printf '%s\n' '{"type":"result","session_id":"sess-claude-1","usage":{"input_tokens":1,"output_tokens":2}}'
else
  printf '%s\n' '{"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"resumed answer"}]}}'
  printf '%s\n' '{"type":"result","session_id":"sess-claude-1"}'
fi
"#
    .replace("__ARGS_LOG__", &args_log.to_string_lossy())
    .replace("__PERM_LOG__", &perm_log.to_string_lossy())
    .replace("__QUESTION_LOG__", &question_log.to_string_lossy())
    .replace("__MARKER__", &marker.to_string_lossy());
    let binary = script_binary(temp.path(), "fake-claude", &script);
    let runtime = runtime_with(
        profile_for(&[ProviderId::new("claude")], None),
        [(ProviderId::new("claude"), binary)],
    );
    let driver = runtime
        .driver(ProviderId::new("claude"), Some(temp.path()))
        .await
        .expect("claude driver");
    let runtime_id = runtime.runtime_manager().runtime_ids()[0].clone();
    let sink = Arc::new(RecordingEventSink::default());
    let handle = driver
        .start_session(
            larkline_contract::ports::agent_driver::StartSessionRequest {
                context: context("session-claude", temp.path()),
                agent_session_id: AgentSessionRecordId::new("agent-claude"),
                cwd: temp.path().to_path_buf(),
                model: None,
                effort: None,
                permissions: permissions_workspace(),
                event_sink: sink.clone(),
            },
        )
        .await
        .expect("start session");
    assert_eq!(
        runtime.runtime_manager().active_session_count(&runtime_id),
        1
    );
    driver
        .send_message(&handle, send_request("turn-1", "hello"))
        .await
        .expect("send first turn");

    let permission = wait_for_event(&sink, "permission request", |event| {
        matches!(event, AgentEvent::PermissionRequested { .. })
    })
    .await;
    let AgentEvent::PermissionRequested { request } = permission.event else {
        unreachable!();
    };
    assert_eq!(request.id.as_str(), "perm-1");
    driver
        .respond_permission(&handle, "perm-1", PermissionDecision::AllowOnce, None)
        .await
        .expect("allow once");

    let question = wait_for_event(&sink, "question request", |event| {
        matches!(event, AgentEvent::QuestionRequested { .. })
    })
    .await;
    let AgentEvent::QuestionRequested { request } = question.event else {
        unreachable!();
    };
    driver
        .respond_question(
            &handle,
            QuestionResponse {
                id: request.id.clone(),
                answers: vec![QuestionAnswer {
                    question_id: "Pick".into(),
                    answers: vec!["A".into()],
                }],
            },
        )
        .await
        .expect("answer question");
    wait_for_event(&sink, "first turn completed", |event| {
        matches!(event, AgentEvent::TurnCompleted)
    })
    .await;
    wait_for_event(
        &sink,
        "first answer",
        |event| matches!(event, AgentEvent::TextDelta { text, .. } if text == "first answer"),
    )
    .await;
    let perm_body = std::fs::read_to_string(&perm_log).unwrap();
    assert!(perm_body.contains("\"behavior\":\"allow\""), "{perm_body}");
    let question_body = std::fs::read_to_string(&question_log).unwrap();
    assert!(question_body.contains("\"A\""), "{question_body}");

    let native_session = driver.session_native_id(&handle);
    assert_eq!(native_session.as_deref(), Some("sess-claude-1"));

    driver
        .send_message(&handle, send_request("turn-2", "again"))
        .await
        .expect("send second turn");
    wait_for_event(
        &sink,
        "resumed answer",
        |event| matches!(event, AgentEvent::TextDelta { text, .. } if text == "resumed answer"),
    )
    .await;
    let args = std::fs::read_to_string(&args_log).unwrap();
    let lines: Vec<_> = args.lines().collect();
    assert!(lines.contains(&"--append-system-prompt-file"), "{args}");
    assert!(
        lines
            .windows(2)
            .any(|pair| pair == ["--resume", "sess-claude-1"]),
        "second turn should resume learned native session; args:\n{args}"
    );
    driver.end_session(&handle).await.unwrap();
    wait_for_event(&sink, "claude session ended", |event| {
        matches!(event, AgentEvent::SessionEnded)
    })
    .await;
    assert_eq!(
        runtime.runtime_manager().active_session_count(&runtime_id),
        0
    );
    driver.shutdown().await.unwrap();
}

#[tokio::test]
async fn claude_process_contract_reports_nonzero_exit_without_terminal_event() {
    let temp = tempfile::tempdir().unwrap();
    let crash = script_binary(
        temp.path(),
        "fake-claude-crash",
        "#!/bin/sh\nIFS= read -r _\nprintf '%s\\n' '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"crash\"}'\nexit 9\n",
    );
    let runtime = runtime_with(
        profile_for(&[ProviderId::new("claude")], None),
        [(ProviderId::new("claude"), crash)],
    );
    let driver = runtime
        .driver(ProviderId::new("claude"), Some(temp.path()))
        .await
        .unwrap();
    let sink = Arc::new(RecordingEventSink::default());
    let handle = driver
        .start_session(
            larkline_contract::ports::agent_driver::StartSessionRequest {
                context: context("session-claude-crash", temp.path()),
                agent_session_id: AgentSessionRecordId::new("agent-claude-crash"),
                cwd: temp.path().to_path_buf(),
                model: None,
                effort: None,
                permissions: permissions_workspace(),
                event_sink: sink.clone(),
            },
        )
        .await
        .unwrap();
    driver
        .send_message(&handle, send_request("turn-claude-crash", "hello"))
        .await
        .unwrap();
    let failed = wait_for_event(&sink, "claude crash failure", |event| {
        matches!(event, AgentEvent::TurnFailed { .. })
    })
    .await;
    let AgentEvent::TurnFailed { error } = failed.event else {
        unreachable!();
    };
    assert!(
        error.message.contains("exited before a terminal event"),
        "{}",
        error.message
    );
    assert_eq!(
        error.kind,
        Some(larkline_kernel::domain::error::AgentErrorKind::ProcessExited)
    );
}

#[tokio::test]
async fn codex_exec_process_contract_streams_and_fails_on_crash() {
    let temp = tempfile::tempdir().unwrap();
    let args_log = temp.path().join("codex-args.log");
    let script = r#"#!/bin/sh
printf '%s\n' "$@" >> __ARGS__
cat >/dev/null
printf '%s\n' '{"type":"thread.started","thread_id":"codex-thread-1"}'
printf '%s\n' '{"type":"turn.started"}'
printf '%s\n' '{"type":"item.started","item":{"id":"cmd-1","type":"command_execution","command":"echo hi"}}'
printf '%s\n' '{"type":"item.completed","item":{"id":"cmd-1","type":"command_execution","exit_code":0,"output":"hi"}}'
printf '%s\n' '{"type":"item.completed","item":{"id":"msg-1","type":"agent_message","text":"codex answer"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":3,"output_tokens":4}}'
"#
    .replace("__ARGS__", &args_log.to_string_lossy());
    let binary = script_binary(temp.path(), "fake-codex-exec", &script);
    let runtime = runtime_with(
        profile_for(&[ProviderId::new("codex")], None),
        [(ProviderId::new("codex"), binary)],
    );
    let driver = runtime
        .driver(ProviderId::new("codex"), Some(temp.path()))
        .await
        .expect("codex driver");
    let sink = Arc::new(RecordingEventSink::default());
    let handle = driver
        .start_session(
            larkline_contract::ports::agent_driver::StartSessionRequest {
                context: context("session-codex", temp.path()),
                agent_session_id: AgentSessionRecordId::new("agent-codex"),
                cwd: temp.path().to_path_buf(),
                model: None,
                effort: None,
                permissions: RunPermissions::default(),
                event_sink: sink.clone(),
            },
        )
        .await
        .expect("start session");
    driver
        .send_message(&handle, send_request("turn-codex", "hello"))
        .await
        .expect("send codex");
    wait_for_event(
        &sink,
        "codex text",
        |event| matches!(event, AgentEvent::TextDelta { text, .. } if text == "codex answer"),
    )
    .await;
    wait_for_event(&sink, "codex tool completed", |event| {
        matches!(event, AgentEvent::ToolCompleted { tool_call_id, .. } if tool_call_id == "cmd-1")
    })
    .await;
    wait_for_event(&sink, "codex turn completed", |event| {
        matches!(event, AgentEvent::TurnCompleted)
    })
    .await;
    assert_eq!(
        driver.session_native_id(&handle).as_deref(),
        Some("codex-thread-1")
    );
    let args = std::fs::read_to_string(&args_log).unwrap();
    assert!(args.lines().any(|arg| arg == "exec"), "{args}");
    assert!(args.lines().any(|arg| arg == "--json"), "{args}");
    driver.shutdown().await.unwrap();

    // A crash before a terminal event must surface as TurnFailed, not a
    // successful completion.
    let crash = script_binary(
        temp.path(),
        "fake-codex-crash",
        "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"type\":\"thread.started\",\"thread_id\":\"crash-thread\"}'\nexit 7\n",
    );
    let crash_runtime = runtime_with(
        profile_for(&[ProviderId::new("codex")], None),
        [(ProviderId::new("codex"), crash)],
    );
    let crash_driver = crash_runtime
        .driver(ProviderId::new("codex"), Some(temp.path()))
        .await
        .unwrap();
    let crash_sink = Arc::new(RecordingEventSink::default());
    let crash_handle = crash_driver
        .start_session(
            larkline_contract::ports::agent_driver::StartSessionRequest {
                context: context("session-codex-crash", temp.path()),
                agent_session_id: AgentSessionRecordId::new("agent-codex-crash"),
                cwd: temp.path().to_path_buf(),
                model: None,
                effort: None,
                permissions: RunPermissions::default(),
                event_sink: crash_sink.clone(),
            },
        )
        .await
        .unwrap();
    crash_driver
        .send_message(&crash_handle, send_request("turn-crash", "hello"))
        .await
        .unwrap();
    let failed = wait_for_event(&crash_sink, "codex crash failure", |event| {
        matches!(event, AgentEvent::TurnFailed { .. })
    })
    .await;
    let AgentEvent::TurnFailed { error } = failed.event else {
        unreachable!();
    };
    assert!(
        error.message.contains("before a terminal event"),
        "{}",
        error.message
    );
    assert!(
        crash_runtime
            .runtime_manager()
            .runtime_infos()
            .iter()
            .all(|info| !info.alive),
        "process exit must mark the runtime dead"
    );
    assert!(
        crash_runtime
            .runtime_manager()
            .is_unknown_turn(&TurnId::from("turn-crash")),
        "crashed turn must be parked unknown for replay protection"
    );
}

#[tokio::test]
async fn codex_app_server_process_contract_roundtrips_approval_and_resume_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  case "$method" in
    initialize)
      printf '{"id":%s,"result":{}}\n' "$id"
      ;;
    thread/resume)
      printf '{"id":%s,"error":{"code":-32000,"message":"thread missing"}}\n' "$id"
      ;;
    thread/start)
      printf '{"id":%s,"result":{"thread":{"id":"thread-new"}}}\n' "$id"
      ;;
    turn/start)
      printf '{"id":%s,"result":{"turn":{"id":"turn-1"}}}\n' "$id"
      printf '%s\n' '{"id":"approval-1","method":"item/commandExecution/requestApproval","params":{"threadId":"thread-new","turnId":"turn-1","itemId":"cmd-1","command":"echo hi","cwd":"/work","reason":"run shell"}}'
      IFS= read -r approval
      printf '%s\n' "$approval" > "__APPROVAL_LOG__"
      printf '%s\n' '{"method":"item/agentMessage/delta","params":{"itemId":"msg-1","delta":"app-server answer"}}'
      printf '%s\n' '{"method":"turn/completed","params":{"turn":{"id":"turn-1","status":"completed"}}}'
      ;;
  esac
done
"#
    .replace("__APPROVAL_LOG__", &temp.path().join("approval.json").to_string_lossy().replace('"', "\\\""));
    let binary = script_binary(temp.path(), "fake-codex-app-server", &script);
    let mut providers = BTreeMap::new();
    providers.insert(
        ProviderId::new("codex"),
        ProviderConfig {
            transport: Some("native_json_rpc".into()),
            mode: Some("app_server".into()),
            ..ProviderConfig::default()
        },
    );
    let runtime = runtime_with(
        profile_for(&[ProviderId::new("codex")], Some(providers)),
        [(ProviderId::new("codex"), binary.clone())],
    );
    let driver = runtime
        .driver(ProviderId::new("codex"), Some(temp.path()))
        .await
        .expect("codex app-server driver");
    let descriptor = driver.describe().await.unwrap();
    assert_eq!(
        descriptor.transport,
        larkline_kernel::domain::AgentTransport::NativeJsonRpc
    );
    let sink = Arc::new(RecordingEventSink::default());
    let handle = driver
        .resume_session(ResumeSessionRequest {
            context: context("session-codex-app", temp.path()),
            agent_session_id: AgentSessionRecordId::new("agent-codex-app"),
            cwd: temp.path().to_path_buf(),
            native_session_id: "thread-old".into(),
            model: None,
            effort: None,
            permissions: permissions_workspace(),
            event_sink: sink.clone(),
        })
        .await
        .expect("resume session");
    driver
        .send_message(&handle, send_request("turn-app", "hello"))
        .await
        .expect("send app-server");
    wait_for_event(
        &sink,
        "resume fallback notice",
        |event| matches!(event, AgentEvent::Notice { message } if message.contains("无法恢复")),
    )
    .await;
    let permission = wait_for_event(&sink, "app-server approval", |event| {
        matches!(event, AgentEvent::PermissionRequested { .. })
    })
    .await;
    let AgentEvent::PermissionRequested { request } = permission.event else {
        unreachable!();
    };
    assert_eq!(request.command.as_deref(), Some("echo hi"));
    driver
        .respond_permission(
            &handle,
            request.id.as_str(),
            PermissionDecision::AllowOnce,
            None,
        )
        .await
        .expect("approval response");
    wait_for_event(
        &sink,
        "app-server text",
        |event| matches!(event, AgentEvent::TextDelta { text, .. } if text == "app-server answer"),
    )
    .await;
    wait_for_event(&sink, "app-server completed", |event| {
        matches!(event, AgentEvent::TurnCompleted)
    })
    .await;
    let approval_log = std::fs::read_to_string(temp.path().join("approval.json")).unwrap();
    assert!(
        approval_log.contains("\"decision\":\"accept\""),
        "{approval_log}"
    );
    driver.shutdown().await.unwrap();
}

fn acp_fake_script(temp: &Path, cancel: bool) -> String {
    let body: String = if cancel {
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n -e 's/.*"id":\("[^"]*"\).*/\1/p' -e 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  case "$method" in
    initialize)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":false,"promptCapabilities":{"image":true,"embeddedContext":true},"sessionCapabilities":{"resume":{}}},"authMethods":[],"agentInfo":{"name":"Fake ACP","version":"0.1.0"}}}\n' "$id"
      ;;
    session/new)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"native-session-cancel"}}\n' "$id"
      ;;
    session/prompt)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"native-session-cancel","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"waiting"}}}}'
      IFS= read -r cancel_line
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$id"
      ;;
  esac
done
"#.to_string()
    } else {
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n -e 's/.*"id":\("[^"]*"\).*/\1/p' -e 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  case "$method" in
    initialize)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":false,"promptCapabilities":{"image":true,"embeddedContext":true},"sessionCapabilities":{"resume":{}}},"authMethods":[],"agentInfo":{"name":"Fake ACP","version":"0.1.0"}}}\n' "$id"
      ;;
    session/new)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"native-session-1"}}\n' "$id"
      ;;
    session/prompt)
      printf '%s\n' '{"jsonrpc":"2.0","id":"srv-perm-1","method":"session/request_permission","params":{"sessionId":"native-session-1","toolCall":{"toolCallId":"call-1","title":"Run command","kind":"execute","rawInput":{"command":"echo hi"}},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"},{"optionId":"deny","name":"Deny","kind":"reject_once"}]}}'
      IFS= read -r permission_response
      if printf '%s' "$permission_response" | grep -q '"optionId":"allow"'; then
        chosen="accepted"
      else
        chosen="rejected"
      fi
      printf '%s\n' "$permission_response" > "__ACP_PERMISSION_LOG__"
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"native-session-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"acp %s"}}}}\n' "$chosen"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#
        .replace(
            "__ACP_PERMISSION_LOG__",
            &temp.join("acp-permission.json").to_string_lossy(),
        )
    };
    body
}

#[tokio::test]
async fn acp_process_contract_roundtrips_permission_for_opencode_and_omp() {
    for kind in [ProviderId::new("opencode"), ProviderId::new("omp")] {
        let temp = tempfile::tempdir().unwrap();
        let binary = script_binary(
            temp.path(),
            &format!("fake-{}", kind.binary_name()),
            &acp_fake_script(temp.path(), false),
        );
        let runtime = runtime_with(profile_for(&[kind], None), [(kind, binary)]);
        let driver = runtime
            .driver(kind, Some(temp.path()))
            .await
            .expect("ACP driver");
        let runtime_id = runtime.runtime_manager().runtime_ids()[0].clone();
        let sink = Arc::new(RecordingEventSink::default());
        let handle = driver
            .start_session(
                larkline_contract::ports::agent_driver::StartSessionRequest {
                    context: context(&format!("session-{}", kind.binary_name()), temp.path()),
                    agent_session_id: AgentSessionRecordId::new(format!(
                        "agent-{}",
                        kind.binary_name()
                    )),
                    cwd: temp.path().to_path_buf(),
                    model: None,
                    effort: None,
                    permissions: permissions_workspace(),
                    event_sink: sink.clone(),
                },
            )
            .await
            .expect("start ACP session");
        assert_eq!(
            handle.native_session_id.as_deref(),
            Some("native-session-1")
        );
        assert_eq!(
            runtime.runtime_manager().active_session_count(&runtime_id),
            1
        );
        driver
            .send_message(&handle, send_request("turn-acp", "hello"))
            .await
            .expect("send ACP prompt");
        let permission = wait_for_event(&sink, "ACP permission", |event| {
            matches!(event, AgentEvent::PermissionRequested { .. })
        })
        .await;
        let AgentEvent::PermissionRequested { request } = permission.event else {
            unreachable!();
        };
        driver
            .respond_permission(
                &handle,
                request.id.as_str(),
                PermissionDecision::AllowOnce,
                None,
            )
            .await
            .expect("allow ACP permission");
        wait_for_event(
            &sink,
            "ACP text",
            |event| matches!(event, AgentEvent::TextDelta { text, .. } if text == "acp accepted"),
        )
        .await;
        wait_for_event(&sink, "ACP completed", |event| {
            matches!(event, AgentEvent::TurnCompleted)
        })
        .await;
        let permission_log =
            std::fs::read_to_string(temp.path().join("acp-permission.json")).unwrap();
        assert!(
            permission_log.contains("\"optionId\":\"allow\""),
            "{permission_log}"
        );
        driver.end_session(&handle).await.unwrap();
        wait_for_event(&sink, "ACP session ended", |event| {
            matches!(event, AgentEvent::SessionEnded)
        })
        .await;
        assert_eq!(
            runtime.runtime_manager().active_session_count(&runtime_id),
            0
        );
        driver.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn acp_process_contract_cancels_inflight_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let binary = script_binary(
        temp.path(),
        "fake-opencode-cancel",
        &acp_fake_script(temp.path(), true),
    );
    let runtime = runtime_with(
        profile_for(&[ProviderId::new("opencode")], None),
        [(ProviderId::new("opencode"), binary)],
    );
    let driver = runtime
        .driver(ProviderId::new("opencode"), Some(temp.path()))
        .await
        .unwrap();
    let sink = Arc::new(RecordingEventSink::default());
    let handle = driver
        .start_session(
            larkline_contract::ports::agent_driver::StartSessionRequest {
                context: context("session-acp-cancel", temp.path()),
                agent_session_id: AgentSessionRecordId::new("agent-acp-cancel"),
                cwd: temp.path().to_path_buf(),
                model: None,
                effort: None,
                permissions: permissions_workspace(),
                event_sink: sink.clone(),
            },
        )
        .await
        .unwrap();
    let turn = driver
        .send_message(&handle, send_request("turn-cancel", "hello"))
        .await
        .unwrap();
    wait_for_event(
        &sink,
        "ACP waiting text",
        |event| matches!(event, AgentEvent::TextDelta { text, .. } if text == "waiting"),
    )
    .await;
    driver.cancel_turn(&handle, &turn).await.unwrap();
    wait_for_event(&sink, "ACP cancelled", |event| {
        matches!(event, AgentEvent::TurnCancelled)
    })
    .await;
    driver.shutdown().await.unwrap();
}

#[tokio::test]
async fn omp_process_contract_roundtrips_permission_and_question() {
    let temp = tempfile::tempdir().unwrap();
    let args_log = temp.path().join("omp-args.log");
    let perm_log = temp.path().join("omp-permission-response.json");
    let question_log = temp.path().join("omp-question-response.json");
    let script = r#"#!/bin/sh
printf '%s\n' "$@" >> __ARGS_LOG__
IFS= read -r prompt_line
prompt_id=$(printf '%s' "$prompt_line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '%s\n' '{"type":"session_metadata","session_id":"omp-sess-1","model":"m"}'
printf '%s\n' '{"id":"omp-perm-1","method":"permission_request","params":{"tool_name":"bash","command":"echo hi","options":[{"id":"allow_once","label":"Allow"}]}}'
IFS= read -r perm_response
printf '%s\n' "$perm_response" > __PERM_LOG__
printf '%s\n' '{"id":"omp-q-1","method":"question_request","params":{"request_id":"q-1","title":"Pick","questions":[{"id":"fruit","header":"Fruit","question":"Which fruit?","options":[{"label":"Apple"}]}]}}'
IFS= read -r question_response
printf '%s\n' "$question_response" > __QUESTION_LOG__
printf '%s\n' '{"type":"text_delta","message_id":"m1","delta":"omp "}'
printf '%s\n' '{"type":"text_delta","message_id":"m1","delta":"answer"}'
printf '%s\n' '{"type":"tool_call","id":"call-1","name":"bash","input":{"command":"echo hi"}}'
printf '%s\n' '{"type":"tool_result","tool_call_id":"call-1","output":"hi","is_error":false}'
printf '%s\n' '{"type":"usage","usage":{"input_tokens":5,"output_tokens":6}}'
printf '{"id":%s,"result":{"session_id":"omp-sess-1","ok":true}}\n' "$prompt_id"
"#
    .replace("__ARGS_LOG__", &args_log.to_string_lossy())
    .replace("__PERM_LOG__", &perm_log.to_string_lossy())
    .replace("__QUESTION_LOG__", &question_log.to_string_lossy());
    let binary = script_binary(temp.path(), "fake-omp", &script);
    let runtime = runtime_with(native_omp_profile(), [(ProviderId::new("omp"), binary)]);
    let driver = runtime
        .driver(ProviderId::new("omp"), Some(temp.path()))
        .await
        .unwrap();
    let runtime_id = runtime.runtime_manager().runtime_ids()[0].clone();
    let sink = Arc::new(RecordingEventSink::default());
    let handle = driver
        .start_session(
            larkline_contract::ports::agent_driver::StartSessionRequest {
                context: context("session-omp", temp.path()),
                agent_session_id: AgentSessionRecordId::new("agent-omp"),
                cwd: temp.path().to_path_buf(),
                model: None,
                effort: None,
                permissions: permissions_workspace(),
                event_sink: sink.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        runtime.runtime_manager().active_session_count(&runtime_id),
        1
    );
    driver
        .send_message(&handle, send_request("turn-omp", "hello"))
        .await
        .unwrap();
    let permission = wait_for_event(&sink, "OMP permission", |event| {
        matches!(event, AgentEvent::PermissionRequested { .. })
    })
    .await;
    let AgentEvent::PermissionRequested { request } = permission.event else {
        unreachable!();
    };
    driver
        .respond_permission(
            &handle,
            request.id.as_str(),
            PermissionDecision::AllowOnce,
            None,
        )
        .await
        .unwrap();
    let question = wait_for_event(&sink, "OMP question", |event| {
        matches!(event, AgentEvent::QuestionRequested { .. })
    })
    .await;
    let AgentEvent::QuestionRequested { request } = question.event else {
        unreachable!();
    };
    driver
        .respond_question(
            &handle,
            QuestionResponse {
                id: request.id.clone(),
                answers: vec![QuestionAnswer {
                    question_id: "fruit".into(),
                    answers: vec!["Apple".into()],
                }],
            },
        )
        .await
        .unwrap();
    wait_for_event(&sink, "OMP completed", |event| {
        matches!(event, AgentEvent::TurnCompleted)
    })
    .await;
    wait_for_event(
        &sink,
        "OMP first delta",
        |event| matches!(event, AgentEvent::TextDelta { text, .. } if text == "omp "),
    )
    .await;
    wait_for_event(
        &sink,
        "OMP second delta",
        |event| matches!(event, AgentEvent::TextDelta { text, .. } if text == "answer"),
    )
    .await;
    wait_for_event(&sink, "OMP tool", |event| {
        matches!(event, AgentEvent::ToolCompleted { tool_call_id, .. } if tool_call_id == "call-1")
    })
    .await;
    assert_eq!(
        driver.session_native_id(&handle).as_deref(),
        Some("omp-sess-1")
    );
    let perm_body = std::fs::read_to_string(&perm_log).unwrap();
    assert!(perm_body.contains("\"allow\":true"), "{perm_body}");
    let question_body = std::fs::read_to_string(&question_log).unwrap();
    assert!(question_body.contains("\"Apple\""), "{question_body}");
    assert!(
        std::fs::read_to_string(&args_log)
            .unwrap()
            .contains("--jsonl")
    );
    driver.end_session(&handle).await.unwrap();
    wait_for_event(&sink, "OMP session ended", |event| {
        matches!(event, AgentEvent::SessionEnded)
    })
    .await;
    assert_eq!(
        runtime.runtime_manager().active_session_count(&runtime_id),
        0
    );
    driver.shutdown().await.unwrap();
}

#[tokio::test]
async fn omp_process_contract_resume_passes_native_session_args() {
    let temp = tempfile::tempdir().unwrap();
    let args_log = temp.path().join("omp-resume-args.log");
    let script = r#"#!/bin/sh
printf '%s\n' "$@" >> __ARGS_LOG__
IFS= read -r prompt
prompt_id=$(printf '%s' "$prompt" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"id":%s,"result":{"session_id":"omp-sess-resume","ok":true}}\n' "$prompt_id"
"#
    .replace("__ARGS_LOG__", &args_log.to_string_lossy());
    let binary = script_binary(temp.path(), "fake-omp-resume", &script);
    let runtime = runtime_with(native_omp_profile(), [(ProviderId::new("omp"), binary)]);
    let driver = runtime
        .driver(ProviderId::new("omp"), Some(temp.path()))
        .await
        .unwrap();
    let sink = Arc::new(RecordingEventSink::default());
    let handle = driver
        .resume_session(ResumeSessionRequest {
            context: context("session-omp-resume", temp.path()),
            agent_session_id: AgentSessionRecordId::new("agent-omp-resume"),
            cwd: temp.path().to_path_buf(),
            native_session_id: "omp-sess-resume".into(),
            model: None,
            effort: None,
            permissions: permissions_workspace(),
            event_sink: sink.clone(),
        })
        .await
        .unwrap();
    assert_eq!(handle.native_session_id.as_deref(), Some("omp-sess-resume"));
    driver
        .send_message(&handle, send_request("turn-omp-resume", "continue"))
        .await
        .unwrap();
    wait_for_event(&sink, "OMP resumed turn completed", |event| {
        matches!(event, AgentEvent::TurnCompleted)
    })
    .await;
    let args = std::fs::read_to_string(&args_log).unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--resume", "omp-sess-resume"]),
        "resume args missing: {args:?}"
    );
    driver.shutdown().await.unwrap();
}

#[tokio::test]
async fn pi_rpc_process_contract_streams_text_and_resumes() {
    let temp = tempfile::tempdir().unwrap();
    let body = r#"#!/bin/sh
printf '%s\n' "$@" > pi-args.log
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  type=$(printf '%s' "$line" | sed -n 's/.*"type":"\([^"]*\)".*/\1/p')
  case "$type" in
    get_state)
      printf '{"id":"%s","type":"response","command":"get_state","success":true,"data":{"sessionId":"pi-session-1","model":{"provider":"mock"}}}\n' "$id"
      ;;
    prompt)
      printf '{"id":"%s","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}\n' "$id"
      printf '%s\n' '{"type":"agent_start"}'
      printf '%s\n' '{"type":"message_start","message":{"role":"assistant","content":[]}}'
      printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"rpc "}}'
      printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"OK"}}'
      printf '%s\n' '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"rpc OK"}]}}'
      printf '%s\n' '{"type":"agent_settled","aborted":false}'
      ;;
  esac
done
"#;
    let binary = script_binary(temp.path(), "fake-pi", body);
    let runtime = runtime_with(
        profile_for(&[ProviderId::new("pi")], None),
        [(ProviderId::new("pi"), binary)],
    );
    let driver = runtime
        .driver(ProviderId::new("pi"), Some(temp.path()))
        .await
        .expect("Pi RPC driver");
    let sink = Arc::new(RecordingEventSink::default());
    let handle = driver
        .start_session(
            larkline_contract::ports::agent_driver::StartSessionRequest {
                context: context("session-pi", temp.path()),
                agent_session_id: AgentSessionRecordId::new("agent-pi"),
                cwd: temp.path().to_path_buf(),
                model: Some("mock/mock-model".to_string()),
                effort: None,
                permissions: permissions_workspace(),
                event_sink: sink.clone(),
            },
        )
        .await
        .expect("start Pi RPC session");
    assert_eq!(handle.native_session_id.as_deref(), Some("pi-session-1"));
    assert_eq!(
        handle.transport,
        larkline_kernel::domain::AgentTransport::NativeJsonRpc
    );
    driver
        .send_message(&handle, send_request("turn-pi", "hello"))
        .await
        .expect("send Pi prompt");
    wait_for_event(
        &sink,
        "Pi text",
        |event| matches!(event, AgentEvent::TextDelta { text, .. } if text == "rpc "),
    )
    .await;
    wait_for_event(&sink, "Pi completed", |event| {
        matches!(event, AgentEvent::TurnCompleted)
    })
    .await;
    let resumed = driver
        .resume_session(
            larkline_contract::ports::agent_driver::ResumeSessionRequest {
                context: context("session-pi-resumed", temp.path()),
                agent_session_id: AgentSessionRecordId::new("agent-pi-resumed"),
                native_session_id: "pi-session-1".to_string(),
                cwd: temp.path().to_path_buf(),
                model: None,
                effort: None,
                permissions: permissions_workspace(),
                event_sink: sink.clone(),
            },
        )
        .await
        .expect("resume Pi RPC session");
    assert_eq!(resumed.native_session_id.as_deref(), Some("pi-session-1"));
    driver.end_session(&handle).await.unwrap();
    let _ = driver.end_session(&resumed).await;
    wait_for_event(&sink, "Pi session ended", |event| {
        matches!(event, AgentEvent::SessionEnded)
    })
    .await;
    driver.shutdown().await.unwrap();
}

#[tokio::test]
async fn pi_rpc_routes_extension_ui_permissions_and_questions() {
    let temp = tempfile::tempdir().unwrap();
    let ui_log = temp.path().join("pi-ui.log");
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  type=$(printf '%s' "$line" | sed -n 's/.*"type":"\([^"]*\)".*/\1/p')
  case "$type" in
    get_state)
      printf '{"id":"%s","type":"response","command":"get_state","success":true,"data":{"sessionId":"pi-ui-session","model":{"provider":"mock"}}}\n' "$id"
      ;;
    prompt)
      printf '{"id":"%s","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}\n' "$id"
      printf '%s\n' '{"type":"extension_ui_request","id":"ui-perm","method":"select","title":"Larkline permission: bash","options":["Allow once","Allow always","Deny"]}'
      IFS= read -r first
      printf '%s\n' "$first" >> "__UI_LOG__"
      printf '%s\n' '{"type":"extension_ui_request","id":"ui-confirm","method":"confirm","title":"Continue?","message":"Proceed?"}'
      IFS= read -r second
      printf '%s\n' "$second" >> "__UI_LOG__"
      printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"ui-done"}}'
      printf '%s\n' '{"type":"agent_settled","aborted":false}'
      ;;
  esac
done
"#
    .replace("__UI_LOG__", &ui_log.to_string_lossy());
    let binary = script_binary(temp.path(), "fake-pi-ui", &body);
    let runtime = runtime_with(
        profile_for(&[ProviderId::new("pi")], None),
        [(ProviderId::new("pi"), binary)],
    );
    let driver = runtime
        .driver(ProviderId::new("pi"), Some(temp.path()))
        .await
        .expect("Pi RPC driver");
    let sink = Arc::new(RecordingEventSink::default());
    let handle = driver
        .start_session(
            larkline_contract::ports::agent_driver::StartSessionRequest {
                context: context("session-pi-ui", temp.path()),
                agent_session_id: AgentSessionRecordId::new("agent-pi-ui"),
                cwd: temp.path().to_path_buf(),
                model: Some("mock/mock-model".to_string()),
                effort: None,
                permissions: permissions_workspace(),
                event_sink: sink.clone(),
            },
        )
        .await
        .expect("start Pi UI session");
    driver
        .send_message(&handle, send_request("turn-ui", "run tool"))
        .await
        .expect("send Pi prompt");
    let permission = wait_for_event(&sink, "Pi permission", |event| {
        matches!(event, AgentEvent::PermissionRequested { .. })
    })
    .await;
    let AgentEvent::PermissionRequested { request } = permission.event else {
        unreachable!();
    };
    assert_eq!(request.provider_id.as_str(), "pi");
    assert_eq!(request.title, "Allow bash?");
    assert!(
        request
            .options
            .iter()
            .any(|option| option.label == "Allow always")
    );
    driver
        .respond_permission(
            &handle,
            request.id.as_str(),
            PermissionDecision::AllowOnce,
            None,
        )
        .await
        .expect("allow Pi permission");
    let question = wait_for_event(&sink, "Pi question", |event| {
        matches!(event, AgentEvent::QuestionRequested { .. })
    })
    .await;
    let AgentEvent::QuestionRequested { request } = question.event else {
        unreachable!();
    };
    driver
        .respond_question(
            &handle,
            QuestionResponse {
                id: request.id.clone(),
                answers: vec![QuestionAnswer {
                    question_id: "0".to_string(),
                    answers: vec!["Yes".to_string()],
                }],
            },
        )
        .await
        .expect("answer Pi question");
    wait_for_event(&sink, "Pi UI completed", |event| {
        matches!(event, AgentEvent::TurnCompleted)
    })
    .await;
    driver.end_session(&handle).await.unwrap();
    driver.shutdown().await.unwrap();
    let log = std::fs::read_to_string(&ui_log).unwrap();
    assert!(log.contains("\"value\":\"Allow once\""), "{log}");
    assert!(log.contains("\"confirmed\":true"), "{log}");
}

#[tokio::test]
async fn pi_rpc_forwards_image_blocks_in_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let prompt_log = temp.path().join("pi-prompt.log");
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"get_state"'*)
      printf '{"id":"%s","type":"response","command":"get_state","success":true,"data":{"sessionId":"pi-image-session","model":{"provider":"mock"}}}\n' "$id"
      ;;
    *'"type":"prompt"'*)
      printf '%s\n' "$line" >> "__PROMPT_LOG__"
      printf '{"id":"%s","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}\n' "$id"
      printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"image-seen"}}'
      printf '%s\n' '{"type":"agent_settled","aborted":false}'
      ;;
  esac
done
"#
    .replace("__PROMPT_LOG__", &prompt_log.to_string_lossy());
    let binary = script_binary(temp.path(), "fake-pi-image", &body);
    let runtime = runtime_with(
        profile_for(&[ProviderId::new("pi")], None),
        [(ProviderId::new("pi"), binary)],
    );
    let driver = runtime
        .driver(ProviderId::new("pi"), Some(temp.path()))
        .await
        .expect("Pi RPC driver");
    let sink = Arc::new(RecordingEventSink::default());
    let handle = driver
        .start_session(
            larkline_contract::ports::agent_driver::StartSessionRequest {
                context: context("session-pi-image", temp.path()),
                agent_session_id: AgentSessionRecordId::new("agent-pi-image"),
                cwd: temp.path().to_path_buf(),
                model: Some("mock/mock-model".to_string()),
                effort: None,
                permissions: permissions_workspace(),
                event_sink: sink.clone(),
            },
        )
        .await
        .expect("start Pi image session");
    driver
        .send_message(
            &handle,
            SendMessageRequest {
                turn_id: TurnId::new("turn-image"),
                message_id: None,
                idempotency_key: "key-image".to_string(),
                content: vec![
                    ContentBlock::text("describe"),
                    ContentBlock::Image {
                        source: larkline_kernel::domain::agent_event::ImageSource::Base64 {
                            media_type: "image/png".to_string(),
                            data: "aGVsbG8=".to_string(),
                        },
                        alt: None,
                    },
                ],
            },
        )
        .await
        .expect("send Pi image prompt");
    wait_for_event(
        &sink,
        "Pi image completed",
        |event| matches!(event, AgentEvent::TextDelta { text, .. } if text == "image-seen"),
    )
    .await;
    wait_for_event(&sink, "Pi image turn completed", |event| {
        matches!(event, AgentEvent::TurnCompleted)
    })
    .await;
    driver.end_session(&handle).await.unwrap();
    driver.shutdown().await.unwrap();
    let log = std::fs::read_to_string(&prompt_log).unwrap();
    assert!(log.contains("\"mimeType\":\"image/png\""), "{log}");
    assert!(log.contains("\"data\":\"aGVsbG8=\""), "{log}");
}
