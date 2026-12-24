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
//! LARKLINE_REAL_PROVIDER=claude,codex,opencode,pi,omp \
//! cargo test -p larkline-agent --test real_agents -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! Optional model overrides use `LARKLINE_REAL_<PROVIDER>_MODEL`, and optional
//! binary overrides use `LARKLINE_REAL_<PROVIDER>_BIN`. Claude and Codex use
//! their configured CLI defaults unless a model override is supplied. OpenCode
//! defaults to its free model; Pi and OMP default to the paid
//! `opencode-go/deepseek-v4.1-flash` model.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use larkline_agent::{DriverAgentRuntime, RecordingEventSink, resolve_executable};
use larkline_core::ports::agent::AgentRuntime;
use larkline_core::ports::agent_driver::{DriverContext, SendMessageRequest, StartSessionRequest};
use larkline_kernel::config::{AgentKind, AgentsConfig, ProfileConfig};
use larkline_kernel::domain::agent_event::{AgentEvent, AgentEventEnvelope, ContentBlock};
use larkline_kernel::domain::permission::{AccessMode, RunPermissions};
use larkline_kernel::domain::{
    AgentSessionRecordId, ConversationScopeId, ProfileId, SessionId, TurnId, WorkspaceId,
};

const SMOKE_TIMEOUT: Duration = Duration::from_secs(120);

/// Serialize real provider calls even if the caller forgets `--test-threads=1`.
static REAL_AGENT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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

fn binary_for(kind: AgentKind, provider: &str) -> Result<PathBuf, String> {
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

fn model_for(kind: AgentKind, provider: &str) -> Option<String> {
    let env_key = format!("LARKLINE_REAL_{}_MODEL", provider.to_ascii_uppercase());
    std::env::var(env_key)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| match kind {
            AgentKind::Claude | AgentKind::Codex => None,
            AgentKind::Opencode => Some("opencode/deepseek-v4.1-flash-free".to_string()),
            AgentKind::Pi | AgentKind::Omp => Some("opencode-go/deepseek-v4.1-flash".to_string()),
        })
}

fn profile_for(kind: AgentKind) -> ProfileConfig {
    ProfileConfig {
        agents: Some(AgentsConfig {
            enabled: Some(vec![kind]),
            ..AgentsConfig::default()
        }),
        ..ProfileConfig::default()
    }
}

fn permissions_workspace() -> RunPermissions {
    RunPermissions {
        default_access: AccessMode::Workspace,
        max_access: AccessMode::Workspace,
        claude_permission_mode: None,
    }
}

fn context(kind: AgentKind, session: &str, cwd: &std::path::Path) -> DriverContext {
    DriverContext {
        profile_id: ProfileId::from("real-agent-smoke"),
        conversation_id: ConversationScopeId::from("real-agent-smoke"),
        session_id: SessionId::from(session),
        workspace_id: WorkspaceId::from(format!("real-agent-{}", kind.binary_name())),
        cwd: cwd.to_path_buf(),
    }
}

async fn wait_for_terminal(sink: &RecordingEventSink) -> Result<Vec<AgentEventEnvelope>, String> {
    let deadline = tokio::time::Instant::now() + SMOKE_TIMEOUT;
    loop {
        let events = sink.events();
        if let Some(event) = events.iter().find(|envelope| {
            matches!(
                envelope.event,
                AgentEvent::TurnCompleted
                    | AgentEvent::TurnFailed { .. }
                    | AgentEvent::TurnCancelled
            )
        }) {
            return match &event.event {
                AgentEvent::TurnCompleted => Ok(events),
                AgentEvent::TurnFailed { error } => Err(format!("turn failed: {}", error.message)),
                AgentEvent::TurnCancelled => Err("turn cancelled".to_string()),
                _ => unreachable!(),
            };
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "timed out after {SMOKE_TIMEOUT:?}; events: {:?}",
                events
                    .iter()
                    .map(|envelope| &envelope.event)
                    .collect::<Vec<_>>()
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn run_smoke(kind: AgentKind, provider: &str) -> Result<(), String> {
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
    let session = format!("real-{provider}-{}", std::process::id());
    let marker = format!("REAL-{}-OK", provider.to_ascii_uppercase());

    let result = async {
        let handle = driver
            .start_session(StartSessionRequest {
                context: context(kind, &session, temp.path()),
                agent_session_id: AgentSessionRecordId::new(format!("agent-{session}")),
                cwd: temp.path().to_path_buf(),
                model,
                effort: None,
                permissions: permissions_workspace(),
                event_sink: sink.clone(),
            })
            .await
            .map_err(|error| format!("start session: {error}"))?;

        driver
            .send_message(
                &handle,
                SendMessageRequest {
                    turn_id: TurnId::from(format!("turn-{provider}-1")),
                    message_id: None,
                    idempotency_key: format!("key-{provider}-1"),
                    content: vec![ContentBlock::text(format!(
                        "Reply with exactly {marker}. Do not call tools."
                    ))],
                },
            )
            .await
            .map_err(|error| format!("send message: {error}"))?;

        let events = wait_for_terminal(&sink).await?;
        let text = events
            .iter()
            .filter_map(|envelope| match &envelope.event {
                AgentEvent::TextDelta { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        let _ = driver.end_session(&handle).await;
        if !text.contains(&marker) {
            return Err(format!(
                "final text did not contain `{marker}`; text={text:?}; events: {:?}",
                events
                    .iter()
                    .map(|envelope| &envelope.event)
                    .collect::<Vec<_>>()
            ));
        }
        Ok(())
    }
    .await;

    let shutdown = driver.shutdown().await;
    match (result, shutdown) {
        (Err(error), _) => Err(error),
        (Ok(()), Err(error)) => Err(format!("shutdown: {error}")),
        (Ok(()), Ok(())) => Ok(()),
    }
}

async fn run_if_selected(kind: AgentKind, provider: &str) {
    if !selected(provider) {
        return;
    }
    let _guard = REAL_AGENT_LOCK.lock().await;
    if let Err(error) = run_smoke(kind, provider).await {
        panic!("real {provider} agent smoke failed: {error}");
    }
    eprintln!("real {provider} agent smoke passed");
}

#[tokio::test]
#[ignore = "requires real claude CLI and LARKLINE_REAL_TESTS=1"]
async fn real_claude_roundtrip() {
    run_if_selected(AgentKind::Claude, "claude").await;
}

#[tokio::test]
#[ignore = "requires real codex CLI and LARKLINE_REAL_TESTS=1"]
async fn real_codex_roundtrip() {
    run_if_selected(AgentKind::Codex, "codex").await;
}

#[tokio::test]
#[ignore = "requires real opencode CLI and LARKLINE_REAL_TESTS=1"]
async fn real_opencode_roundtrip() {
    run_if_selected(AgentKind::Opencode, "opencode").await;
}

#[tokio::test]
#[ignore = "requires real pi CLI and LARKLINE_REAL_TESTS=1"]
async fn real_pi_roundtrip() {
    run_if_selected(AgentKind::Pi, "pi").await;
}

#[tokio::test]
#[ignore = "requires real omp CLI and LARKLINE_REAL_TESTS=1"]
async fn real_omp_roundtrip() {
    run_if_selected(AgentKind::Omp, "omp").await;
}
