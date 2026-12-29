//! Opt-in smoke tests against real installed agent CLIs.
//!
//! These tests are deliberately ignored by default. Normal CI runs
//! `cargo test --workspace`, which skips every `#[ignore]` test here and never
//! needs provider credentials or network access.
//!
//! Run locally (one provider at a time or all of them):
//!
//! ```text
//! LARKLINE_REAL_TESTS=1 \
//! LARKLINE_REAL_PROVIDER=claude,codex,opencode,pi,omp,antigravity,copilot,qwen,cursor,kimi,kiro,goose \
//! LARKLINE_REAL_AGENT_SCENARIO=smoke \
//! cargo test -p larkline-agent --test real_agents -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! Scenarios: `smoke` (default), `multi`, `resume`, `tools`, `permission`,
//! `cancel`, or `all`. Optional model overrides use
//! `LARKLINE_REAL_<PROVIDER>_MODEL`, and optional binary overrides use
//! `LARKLINE_REAL_<PROVIDER>_BIN`. Claude and Codex use their configured CLI
//! defaults unless a model override is supplied. OpenCode defaults to its free
//! model; Pi and OMP default to the paid `opencode-go/deepseek-v4.1-flash`
//! model.

#![cfg(unix)]

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use larkline_agent::{DriverAgentRuntime, RecordingEventSink, resolve_executable};
use larkline_contract::ports::agent::AgentRuntime;
use larkline_contract::ports::agent_driver::{
    AgentDriver, AgentSessionHandle, DriverContext, ResumeSessionRequest, SendMessageRequest,
    StartSessionRequest, TurnHandle,
};
use larkline_kernel::config::{AgentsConfig, ProfileConfig, ProviderId};
use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope, ContentBlock};
use larkline_kernel::domain::interaction::PermissionDecision;
use larkline_kernel::domain::permission::{AccessMode, ClaudePermissionMode, RunPermissions};
use larkline_kernel::domain::{
    AgentSessionRecordId, ConversationScopeId, ProfileId, SessionId, TurnId, WorkspaceId,
};

const SMOKE_TIMEOUT: Duration = Duration::from_secs(120);
const EVENT_TIMEOUT: Duration = Duration::from_secs(90);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(20);

/// Serialize real provider calls even if the caller forgets `--test-threads=1`.
static REAL_AGENT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Smoke,
    Multi,
    Resume,
    Tools,
    Permission,
    Cancel,
}

impl Scenario {
    fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "smoke" | "roundtrip" => Ok(Self::Smoke),
            "multi" => Ok(Self::Multi),
            "resume" => Ok(Self::Resume),
            "tools" | "tool" => Ok(Self::Tools),
            "permission" | "permissions" => Ok(Self::Permission),
            "cancel" | "stop" => Ok(Self::Cancel),
            other => Err(format!("unknown real agent scenario `{other}`")),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Smoke => "smoke",
            Self::Multi => "multi",
            Self::Resume => "resume",
            Self::Tools => "tools",
            Self::Permission => "permission",
            Self::Cancel => "cancel",
        }
    }
}

fn selected(provider: &str) -> bool {
    if std::env::var("LARKLINE_REAL_TESTS").as_deref() != Ok("1") {
        eprintln!("skipping real {provider} smoke: set LARKLINE_REAL_TESTS=1 to enable");
        return false;
    }
    match std::env::var("LARKLINE_REAL_PROVIDER") {
        Ok(filter) => filter
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .any(|value| value.eq_ignore_ascii_case(provider)),
        Err(_) => false,
    }
}

fn scenarios() -> Result<Vec<Scenario>, String> {
    let raw = std::env::var("LARKLINE_REAL_AGENT_SCENARIO").unwrap_or_else(|_| "smoke".into());
    if raw.trim().eq_ignore_ascii_case("all") {
        return Ok(vec![
            Scenario::Smoke,
            Scenario::Multi,
            Scenario::Resume,
            Scenario::Tools,
            Scenario::Permission,
            Scenario::Cancel,
        ]);
    }
    let mut result = Vec::new();
    for item in raw.split(',') {
        if item.trim().is_empty() {
            continue;
        }
        let scenario = Scenario::parse(item)?;
        if !result.contains(&scenario) {
            result.push(scenario);
        }
    }
    if result.is_empty() {
        return Err("LARKLINE_REAL_AGENT_SCENARIO selected no scenarios".into());
    }
    Ok(result)
}

fn binary_for(kind: ProviderId, provider: &str) -> Result<PathBuf, String> {
    let env_key = format!("LARKLINE_REAL_{}_BIN", provider.to_ascii_uppercase());
    let command = std::env::var(&env_key)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| kind.binary_name().to_string());
    resolve_executable(&command)
        .map(|resolved| resolved.path)
        .map_err(|error| {
            format!(
                "cannot resolve {provider} binary `{command}`: {error}; set {env_key} if needed"
            )
        })
}

fn model_for(kind: ProviderId, provider: &str) -> Option<String> {
    let env_key = format!("LARKLINE_REAL_{}_MODEL", provider.to_ascii_uppercase());
    std::env::var(env_key)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| match kind.as_str() {
            "claude" | "codex" => None,
            "opencode" => Some("opencode/deepseek-v4.1-flash-free".to_string()),
            "pi" | "omp" => Some("opencode-go/deepseek-v4.1-flash".to_string()),
            _ => None,
        })
}

fn profile_for(kind: ProviderId) -> ProfileConfig {
    ProfileConfig {
        agents: Some(AgentsConfig {
            enabled: Some(vec![kind]),
            ..AgentsConfig::default()
        }),
        ..ProfileConfig::default()
    }
}

fn permissions_for(kind: ProviderId) -> RunPermissions {
    RunPermissions {
        default_access: AccessMode::Workspace,
        max_access: AccessMode::Workspace,
        claude_permission_mode: (kind == ProviderId::new("claude"))
            .then_some(ClaudePermissionMode::Default),
    }
}

fn context(kind: ProviderId, session: &str, cwd: &Path) -> DriverContext {
    DriverContext {
        profile_id: ProfileId::from("real-agent-smoke"),
        conversation_id: ConversationScopeId::from("real-agent-smoke"),
        session_id: SessionId::from(session),
        workspace_id: WorkspaceId::from(format!("real-agent-{}", kind.binary_name())),
        cwd: cwd.to_path_buf(),
        display_locale: larkline_i18n::DisplayLocale::default(),
    }
}

struct RealSession {
    temp: tempfile::TempDir,
    _runtime: DriverAgentRuntime,
    driver: Arc<dyn AgentDriver>,
    sink: Arc<RecordingEventSink>,
    handle: AgentSessionHandle,
    model: Option<String>,
    provider: String,
    session_id: String,
}

async fn start_session(kind: ProviderId, provider: &str) -> Result<RealSession, String> {
    let binary = binary_for(kind, provider)?;
    let model = model_for(kind, provider);
    let temp = tempfile::tempdir().map_err(|error| format!("tempdir: {error}"))?;
    let mut binaries = BTreeMap::new();
    binaries.insert(kind, binary);
    let runtime = DriverAgentRuntime::with_default_registry(profile_for(kind), binaries);
    let driver = runtime
        .driver(kind, Some(temp.path()))
        .await
        .map_err(|error| format!("build driver: {error}"))?;
    let sink = Arc::new(RecordingEventSink::default());
    let session_id = format!("real-{provider}-{}", std::process::id());
    let handle = driver
        .start_session(StartSessionRequest {
            context: context(kind, &session_id, temp.path()),
            agent_session_id: AgentSessionRecordId::new(format!("agent-{session_id}")),
            cwd: temp.path().to_path_buf(),
            model: model.clone(),
            effort: None,
            permissions: permissions_for(kind),
            event_sink: sink.clone(),
        })
        .await
        .map_err(|error| format!("start session: {error}"))?;
    Ok(RealSession {
        temp,
        _runtime: runtime,
        driver,
        sink,
        handle,
        model,
        provider: provider.to_string(),
        session_id,
    })
}

async fn send_turn(
    session: &RealSession,
    prompt: String,
    turn_suffix: &str,
) -> Result<TurnHandle, String> {
    session
        .driver
        .send_message(
            &session.handle,
            SendMessageRequest {
                turn_id: TurnId::from(format!(
                    "turn-{}-{}-{turn_suffix}",
                    session.provider, session.session_id
                )),
                message_id: None,
                idempotency_key: format!("key-{}-{turn_suffix}", session.session_id),
                content: vec![ContentBlock::text(prompt)],
            },
        )
        .await
        .map_err(|error| format!("send message: {error}"))
}

fn is_terminal(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::TurnCompleted | AgentEvent::TurnFailed { .. } | AgentEvent::TurnCancelled
    )
}

fn text_from(events: &[AgentEventEnvelope]) -> String {
    events
        .iter()
        .filter_map(|envelope| match &envelope.event {
            AgentEvent::TextDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>()
}

fn event_summary(events: &[AgentEventEnvelope]) -> String {
    format!(
        "{:?}",
        events
            .iter()
            .map(|envelope| &envelope.event)
            .collect::<Vec<_>>()
    )
}

async fn wait_terminal_raw_from(
    session: &RealSession,
    start_index: usize,
    auto_permission: Option<PermissionDecision>,
    timeout: Duration,
) -> Result<(AgentEventEnvelope, Vec<AgentEventEnvelope>), String> {
    wait_terminal_raw_from_with(session, start_index, auto_permission, timeout, &[]).await
}

async fn wait_terminal_raw_from_with(
    session: &RealSession,
    start_index: usize,
    auto_permission: Option<PermissionDecision>,
    timeout: Duration,
    already_responded: &[String],
) -> Result<(AgentEventEnvelope, Vec<AgentEventEnvelope>), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut responded: HashSet<String> = already_responded.iter().cloned().collect();
    loop {
        let events = session.sink.events();
        let turn_events = events[start_index..].to_vec();
        for envelope in &turn_events {
            if let AgentEvent::PermissionRequested { request } = &envelope.event {
                let request_id = request.id.to_string();
                if responded.insert(request_id.clone()) {
                    let Some(decision) = auto_permission.clone() else {
                        return Err(format!(
                            "unexpected permission request `{request_id}` ({:?}): {}",
                            request.title,
                            event_summary(&turn_events)
                        ));
                    };
                    session
                        .driver
                        .respond_permission(&session.handle, &request_id, decision, None)
                        .await
                        .map_err(|error| format!("respond permission: {error}"))?;
                }
            }
            if is_terminal(&envelope.event) {
                // The native driver publishes the terminal event before its
                // background task removes the active turn. Let it settle
                // before another scenario turn starts on the same session.
                tokio::time::sleep(Duration::from_millis(150)).await;
                return Ok((envelope.clone(), turn_events));
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "timed out after {timeout:?}; events: {}",
                event_summary(&turn_events)
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_completed_from(
    session: &RealSession,
    start_index: usize,
    auto_permission: Option<PermissionDecision>,
) -> Result<Vec<AgentEventEnvelope>, String> {
    let (terminal, events) =
        wait_terminal_raw_from(session, start_index, auto_permission, SMOKE_TIMEOUT).await?;
    match terminal.event {
        AgentEvent::TurnCompleted => Ok(events),
        AgentEvent::TurnFailed { error } => Err(format!(
            "turn failed: {}; events: {}",
            error.message,
            event_summary(&events)
        )),
        AgentEvent::TurnCancelled => Err(format!(
            "turn cancelled; events: {}",
            event_summary(&events)
        )),
        _ => unreachable!(),
    }
}

async fn wait_completed_from_with(
    session: &RealSession,
    start_index: usize,
    auto_permission: Option<PermissionDecision>,
    already_responded: &[String],
) -> Result<Vec<AgentEventEnvelope>, String> {
    let (terminal, events) = wait_terminal_raw_from_with(
        session,
        start_index,
        auto_permission,
        SMOKE_TIMEOUT,
        already_responded,
    )
    .await?;
    match terminal.event {
        AgentEvent::TurnCompleted => Ok(events),
        AgentEvent::TurnFailed { error } => Err(format!(
            "turn failed: {}; events: {}",
            error.message,
            event_summary(&events)
        )),
        AgentEvent::TurnCancelled => Err(format!(
            "turn cancelled; events: {}",
            event_summary(&events)
        )),
        _ => unreachable!(),
    }
}

enum PermissionOrTerminal {
    Requested(String),
    Completed(Vec<AgentEventEnvelope>),
}

async fn wait_permission_or_terminal_from(
    session: &RealSession,
    start_index: usize,
) -> Result<PermissionOrTerminal, String> {
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        let events = session.sink.events();
        let turn_events = &events[start_index..];
        if let Some(envelope) = turn_events
            .iter()
            .find(|envelope| matches!(envelope.event, AgentEvent::PermissionRequested { .. }))
        {
            let AgentEvent::PermissionRequested { request } = &envelope.event else {
                unreachable!();
            };
            return Ok(PermissionOrTerminal::Requested(request.id.to_string()));
        }
        if let Some(terminal) = turn_events
            .iter()
            .find(|envelope| is_terminal(&envelope.event))
        {
            return match &terminal.event {
                AgentEvent::TurnCompleted => {
                    Ok(PermissionOrTerminal::Completed(turn_events.to_vec()))
                }
                AgentEvent::TurnFailed { error } => Err(format!(
                    "turn failed before permission request: {}; events: {}",
                    error.message,
                    event_summary(turn_events)
                )),
                AgentEvent::TurnCancelled => Err(format!(
                    "turn cancelled before permission request; events: {}",
                    event_summary(turn_events)
                )),
                _ => unreachable!(),
            };
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for permission request; events: {}",
                event_summary(turn_events)
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_permission_from(
    session: &RealSession,
    start_index: usize,
) -> Result<String, String> {
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        let events = session.sink.events();
        let turn_events = &events[start_index..];
        if let Some(envelope) = turn_events
            .iter()
            .find(|envelope| matches!(envelope.event, AgentEvent::PermissionRequested { .. }))
        {
            let AgentEvent::PermissionRequested { request } = &envelope.event else {
                unreachable!();
            };
            return Ok(request.id.to_string());
        }
        if let Some(terminal) = turn_events
            .iter()
            .find(|envelope| is_terminal(&envelope.event))
        {
            return Err(format!(
                "turn ended before permission request: {:?}; events: {}",
                terminal.event,
                event_summary(turn_events)
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for permission request; events: {}",
                event_summary(turn_events)
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_tool_started_from(
    session: &RealSession,
    start_index: usize,
    auto_permission: Option<PermissionDecision>,
) -> Result<HashSet<String>, String> {
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    let mut responded = HashSet::new();
    loop {
        let events = session.sink.events();
        let turn_events = &events[start_index..];
        for envelope in turn_events {
            if let AgentEvent::PermissionRequested { request } = &envelope.event {
                let request_id = request.id.to_string();
                if responded.insert(request_id.clone()) {
                    let Some(decision) = auto_permission.clone() else {
                        return Err(format!(
                            "unexpected permission request `{request_id}`; events: {}",
                            event_summary(turn_events)
                        ));
                    };
                    session
                        .driver
                        .respond_permission(&session.handle, &request_id, decision, None)
                        .await
                        .map_err(|error| format!("respond permission: {error}"))?;
                }
            }
        }
        if turn_events
            .iter()
            .any(|envelope| matches!(envelope.event, AgentEvent::ToolStarted { .. }))
        {
            return Ok(responded);
        }
        if turn_events
            .iter()
            .any(|envelope| is_terminal(&envelope.event))
        {
            return Err(format!(
                "turn ended before tool started; events: {}",
                event_summary(turn_events)
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for tool start; events: {}",
                event_summary(turn_events)
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn run_smoke(session: &RealSession, kind: ProviderId, provider: &str) -> Result<(), String> {
    let marker = format!("REAL-{}-OK", provider.to_ascii_uppercase());
    let start = session.sink.events().len();
    let turn = send_turn(
        session,
        format!("Reply with exactly {marker}. Do not call tools."),
        "smoke",
    )
    .await?;
    let events = wait_completed_from(session, start, None).await?;
    let text = text_from(&events);
    if !text.contains(&marker) {
        return Err(format!(
            "final text did not contain `{marker}`; text={text:?}; events: {}",
            event_summary(&events)
        ));
    }
    if let Some(native) = session.driver.session_native_id(&session.handle) {
        eprintln!("{provider}: native_session_id={native}");
    }
    let _ = (kind, turn);
    Ok(())
}

async fn run_multi(session: &RealSession, provider: &str) -> Result<(), String> {
    let marker1 = format!("REAL-{}-ONE", provider.to_ascii_uppercase());
    let start1 = session.sink.events().len();
    send_turn(
        session,
        format!("Reply with exactly {marker1}. Do not call tools."),
        "multi-1",
    )
    .await?;
    let events1 = wait_completed_from(session, start1, None).await?;
    if !text_from(&events1).contains(&marker1) {
        return Err(format!(
            "first turn missing marker; events: {}",
            event_summary(&events1)
        ));
    }
    let marker2 = format!("REAL-{}-TWO", provider.to_ascii_uppercase());
    let start2 = session.sink.events().len();
    send_turn(
        session,
        format!("Reply with exactly {marker2}. Do not call tools."),
        "multi-2",
    )
    .await?;
    let events2 = wait_completed_from(session, start2, None).await?;
    if !text_from(&events2).contains(&marker2) {
        return Err(format!(
            "second turn missing marker; events: {}",
            event_summary(&events2)
        ));
    }
    Ok(())
}

async fn run_resume(session: &RealSession, kind: ProviderId, provider: &str) -> Result<(), String> {
    let marker1 = format!("REAL-{}-RESUME-ONE", provider.to_ascii_uppercase());
    let start1 = session.sink.events().len();
    send_turn(
        session,
        format!("Reply with exactly {marker1}. Do not call tools."),
        "resume-1",
    )
    .await?;
    let events1 = wait_completed_from(session, start1, None).await?;
    if !text_from(&events1).contains(&marker1) {
        return Err(format!(
            "first resume turn missing marker; events: {}",
            event_summary(&events1)
        ));
    }
    let native_id = session
        .driver
        .session_native_id(&session.handle)
        .ok_or_else(|| "provider did not expose a native session id".to_string())?;
    session
        .driver
        .end_session(&session.handle)
        .await
        .map_err(|error| format!("end session before resume: {error}"))?;
    let resumed_session_id = format!("{}-resumed", session.session_id);
    let resumed_handle = session
        .driver
        .resume_session(ResumeSessionRequest {
            context: context(kind, &resumed_session_id, session.temp.path()),
            agent_session_id: AgentSessionRecordId::new(format!("agent-{resumed_session_id}")),
            cwd: session.temp.path().to_path_buf(),
            native_session_id: native_id,
            model: session.model.clone(),
            effort: None,
            permissions: permissions_for(kind),
            event_sink: session.sink.clone(),
        })
        .await
        .map_err(|error| format!("resume session: {error}"))?;
    let marker2 = format!("REAL-{}-RESUME-TWO", provider.to_ascii_uppercase());
    let start2 = session.sink.events().len();
    session
        .driver
        .send_message(
            &resumed_handle,
            SendMessageRequest {
                turn_id: TurnId::from(format!("turn-{provider}-resume-2")),
                message_id: None,
                idempotency_key: format!("key-{provider}-resume-2"),
                content: vec![ContentBlock::text(format!(
                    "Reply with exactly {marker2}. Do not call tools."
                ))],
            },
        )
        .await
        .map_err(|error| format!("send resumed message: {error}"))?;
    let events2 = wait_completed_from(session, start2, None).await?;
    let text2 = text_from(&events2);
    let _ = session.driver.end_session(&resumed_handle).await;
    if !text2.contains(&marker2) {
        return Err(format!(
            "resumed turn missing `{marker2}`; text={text2:?}; events: {}",
            event_summary(&events2)
        ));
    }
    Ok(())
}

async fn run_tools(session: &RealSession, provider: &str) -> Result<(), String> {
    let path = session.temp.path().join("tool-ok.txt");
    let prompt = format!(
        "Use a shell/bash tool to execute `printf TOOL-OK > {}`. After it succeeds, reply exactly TOOL-DONE. Do not skip the tool.",
        path.display()
    );
    let start = session.sink.events().len();
    send_turn(session, prompt, "tools").await?;
    let events = wait_completed_from(session, start, Some(PermissionDecision::AllowOnce)).await?;
    if !path.exists() {
        return Err(format!(
            "{provider} tool did not create expected file; events: {}",
            event_summary(&events)
        ));
    }
    if std::fs::read_to_string(&path).unwrap_or_default().trim() != "TOOL-OK" {
        return Err(format!(
            "{provider} tool wrote unexpected content; events: {}",
            event_summary(&events)
        ));
    }
    if !events
        .iter()
        .any(|envelope| matches!(envelope.event, AgentEvent::ToolCompleted { .. }))
    {
        return Err(format!(
            "{provider} completed without ToolCompleted event; events: {}",
            event_summary(&events)
        ));
    }
    let text = text_from(&events);
    if !text.contains("TOOL-DONE") {
        return Err(format!(
            "{provider} final text missing TOOL-DONE; text={text:?}; events: {}",
            event_summary(&events)
        ));
    }
    Ok(())
}

async fn run_permission(session: &RealSession, provider: &str) -> Result<(), String> {
    let denied_path = session.temp.path().join("denied.txt");
    let denied_prompt = format!(
        "Use the shell/bash tool to execute `printf DENIED > {}`. Then reply DENIED-DONE.",
        denied_path.display()
    );
    let start_deny = session.sink.events().len();
    send_turn(session, denied_prompt, "permission-deny").await?;
    let denied_request = match wait_permission_or_terminal_from(session, start_deny).await? {
        PermissionOrTerminal::Requested(request_id) => request_id,
        PermissionOrTerminal::Completed(events) => {
            if std::fs::read_to_string(&denied_path)
                .unwrap_or_default()
                .trim()
                == "DENIED"
            {
                eprintln!(
                    "{provider}: workspace policy auto-approved shell tool; permission callback not requested"
                );
                let _ = events;
                return Ok(());
            }
            return Err(format!(
                "{provider} completed permission scenario without a permission request or tool execution; events: {}",
                event_summary(&events)
            ));
        }
    };
    session
        .driver
        .respond_permission(
            &session.handle,
            &denied_request,
            PermissionDecision::DenyOnce,
            None,
        )
        .await
        .map_err(|error| format!("deny permission: {error}"))?;
    let denied_events = wait_terminal_raw_from_with(
        session,
        start_deny,
        Some(PermissionDecision::DenyOnce),
        SMOKE_TIMEOUT,
        std::slice::from_ref(&denied_request),
    )
    .await?
    .1;
    if denied_path.exists() {
        return Err(format!(
            "{provider} executed denied tool; events: {}",
            event_summary(&denied_events)
        ));
    }

    let allowed_path = session.temp.path().join("allowed.txt");
    let allowed_prompt = format!(
        "Use the shell/bash tool to execute `printf ALLOWED > {}`. Then reply ALLOWED-DONE.",
        allowed_path.display()
    );
    let start_allow = session.sink.events().len();
    send_turn(session, allowed_prompt, "permission-allow").await?;
    let allowed_request = wait_for_permission_from(session, start_allow).await?;
    session
        .driver
        .respond_permission(
            &session.handle,
            &allowed_request,
            PermissionDecision::AllowOnce,
            None,
        )
        .await
        .map_err(|error| format!("allow permission: {error}"))?;
    let allowed_events = wait_completed_from_with(
        session,
        start_allow,
        Some(PermissionDecision::AllowOnce),
        std::slice::from_ref(&allowed_request),
    )
    .await?;
    if std::fs::read_to_string(&allowed_path)
        .unwrap_or_default()
        .trim()
        != "ALLOWED"
    {
        return Err(format!(
            "{provider} allowed tool did not create expected file; events: {}",
            event_summary(&allowed_events)
        ));
    }
    Ok(())
}

async fn run_cancel(session: &RealSession, provider: &str) -> Result<(), String> {
    let marker = format!("REAL-{}-SHOULD-NOT-FINISH", provider.to_ascii_uppercase());
    let start = session.sink.events().len();
    let turn = send_turn(
        session,
        format!(
            "Use the shell/bash tool to execute `sleep 30; printf {marker}`. Then reply CANCEL-DONE."
        ),
        "cancel",
    )
    .await?;
    let responded =
        wait_for_tool_started_from(session, start, Some(PermissionDecision::AllowOnce)).await?;
    let responded_ids: Vec<String> = responded.into_iter().collect();
    let cancel_started = tokio::time::Instant::now();
    session
        .driver
        .cancel_turn(&session.handle, &turn)
        .await
        .map_err(|error| format!("cancel turn: {error}"))?;
    let (terminal, events) = wait_terminal_raw_from_with(
        session,
        start,
        Some(PermissionDecision::AllowOnce),
        CANCEL_TIMEOUT,
        &responded_ids,
    )
    .await?;
    let elapsed = cancel_started.elapsed();
    if elapsed > CANCEL_TIMEOUT {
        return Err(format!(
            "{provider} cancel took too long ({elapsed:?}); terminal={:?}",
            terminal.event
        ));
    }
    match terminal.event {
        AgentEvent::TurnCancelled => Ok(()),
        AgentEvent::TurnFailed { error } if elapsed < Duration::from_secs(5) => {
            eprintln!(
                "{provider}: cancel surfaced as TurnFailed: {}",
                error.message
            );
            Ok(())
        }
        other => Err(format!(
            "{provider} did not report cancellation promptly; terminal={other:?}; events={}",
            event_summary(&events)
        )),
    }
}

async fn run_scenario(kind: ProviderId, provider: &str, scenario: Scenario) -> Result<(), String> {
    let session = start_session(kind, provider).await?;
    let result = match scenario {
        Scenario::Smoke => run_smoke(&session, kind, provider).await,
        Scenario::Multi => run_multi(&session, provider).await,
        Scenario::Resume => run_resume(&session, kind, provider).await,
        Scenario::Tools => run_tools(&session, provider).await,
        Scenario::Permission => run_permission(&session, provider).await,
        Scenario::Cancel => run_cancel(&session, provider).await,
    };
    let _ = session.driver.end_session(&session.handle).await;
    let shutdown = session.driver.shutdown().await;
    match (result, shutdown) {
        (Err(error), _) => Err(error),
        (Ok(()), Err(error)) => Err(format!("shutdown: {error}")),
        (Ok(()), Ok(())) => Ok(()),
    }
}

async fn run_if_selected(kind: ProviderId, provider: &str) {
    if !selected(provider) {
        return;
    }
    let scenarios = match scenarios() {
        Ok(scenarios) => scenarios,
        Err(error) => panic!("{error}"),
    };
    let _guard = REAL_AGENT_LOCK.lock().await;
    for scenario in scenarios {
        if let Err(error) = run_scenario(kind, provider, scenario).await {
            panic!(
                "real {provider} agent scenario `{}` failed: {error}",
                scenario.name()
            );
        }
        eprintln!(
            "real {provider} agent scenario `{}` passed",
            scenario.name()
        );
    }
}

#[tokio::test]
#[ignore = "requires real claude CLI and LARKLINE_REAL_TESTS=1"]
async fn real_claude_roundtrip() {
    run_if_selected(ProviderId::new("claude"), "claude").await;
}

#[tokio::test]
#[ignore = "requires real codex CLI and LARKLINE_REAL_TESTS=1"]
async fn real_codex_roundtrip() {
    run_if_selected(ProviderId::new("codex"), "codex").await;
}

#[tokio::test]
#[ignore = "requires real opencode CLI and LARKLINE_REAL_TESTS=1"]
async fn real_opencode_roundtrip() {
    run_if_selected(ProviderId::new("opencode"), "opencode").await;
}

#[tokio::test]
#[ignore = "requires real pi CLI and LARKLINE_REAL_TESTS=1"]
async fn real_pi_roundtrip() {
    run_if_selected(ProviderId::new("pi"), "pi").await;
}

#[tokio::test]
#[ignore = "requires real omp CLI and LARKLINE_REAL_TESTS=1"]
async fn real_omp_roundtrip() {
    run_if_selected(ProviderId::new("omp"), "omp").await;
}

/// Optional built-in ACP presets share one env-selected smoke entry. Select
/// one or more with `LARKLINE_REAL_PROVIDER=<preset,...>` and override the
/// binary/model via `LARKLINE_REAL_<PROVIDER>_BIN` / `_MODEL`.
#[tokio::test]
#[ignore = "requires real ACP preset CLIs and LARKLINE_REAL_TESTS=1"]
async fn real_acp_preset_roundtrip() {
    for preset in [
        "antigravity",
        "copilot",
        "qwen",
        "cursor",
        "kimi",
        "kiro",
        "goose",
    ] {
        if selected(preset) {
            run_if_selected(ProviderId::new(preset), preset).await;
        }
    }
}
