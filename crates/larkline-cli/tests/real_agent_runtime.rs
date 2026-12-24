//! Opt-in integration smoke through CoreRuntime + real provider + fake Lark.
//!
//! Skipped by default. Run with:
//! `LARKLINE_REAL_TESTS=1 LARKLINE_REAL_PROVIDER=claude cargo test -p larkline-cli --test real_agent_runtime -- --ignored --nocapture`

#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use larkline_agent::{DriverAgentRuntime, resolve_executable};
use larkline_core::config::{
    AgentKind, AgentsConfig, MessageReplyMode, Preferences, ProfileConfig, SessionDefaults,
};
use larkline_core::domain::message::InboundMessage;
use larkline_core::test_support::{RuntimeHarness, TestPlatform, build_runtime_harness};
use serde_json::json;

fn selected_providers() -> Vec<(AgentKind, &'static str)> {
    if std::env::var("LARKLINE_REAL_TESTS").as_deref() != Ok("1") {
        eprintln!("skipping real provider runtime smoke: set LARKLINE_REAL_TESTS=1 to enable");
        return Vec::new();
    }
    let raw = std::env::var("LARKLINE_REAL_PROVIDER")
        .unwrap_or_else(|_| "claude,codex,opencode,pi,omp".into());
    let mut providers = Vec::new();
    for part in raw.split(',') {
        let provider = part.trim().to_ascii_lowercase();
        let kind = match provider.as_str() {
            "claude" => Some((AgentKind::Claude, "claude")),
            "codex" => Some((AgentKind::Codex, "codex")),
            "opencode" => Some((AgentKind::Opencode, "opencode")),
            "pi" => Some((AgentKind::Pi, "pi")),
            "omp" => Some((AgentKind::Omp, "omp")),
            "" => None,
            other => panic!("unknown provider `{other}`"),
        };
        if let Some(kind) = kind {
            providers.push(kind);
        }
    }
    providers
}

fn binary_for(kind: AgentKind, provider: &str) -> PathBuf {
    let command = std::env::var(format!(
        "LARKLINE_REAL_{}_BIN",
        provider.to_ascii_uppercase()
    ))
    .ok()
    .filter(|value| !value.trim().is_empty())
    .unwrap_or_else(|| kind.binary_name().to_string());
    resolve_executable(&command)
        .unwrap_or_else(|error| panic!("cannot resolve {provider} binary `{command}`: {error}"))
        .path
}

fn model_for(kind: AgentKind, provider: &str) -> Option<String> {
    std::env::var(format!(
        "LARKLINE_REAL_{}_MODEL",
        provider.to_ascii_uppercase()
    ))
    .ok()
    .filter(|value| !value.trim().is_empty())
    .or_else(|| match kind {
        AgentKind::Claude | AgentKind::Codex => None,
        AgentKind::Opencode => Some("opencode/deepseek-v4.1-flash-free".to_string()),
        AgentKind::Pi | AgentKind::Omp => Some("opencode-go/deepseek-v4.1-flash".to_string()),
    })
}

fn profile_for(kind: AgentKind, provider: &str) -> ProfileConfig {
    ProfileConfig {
        agent_kind: kind,
        defaults: Some(SessionDefaults {
            agent: Some(kind),
            model: model_for(kind, provider),
            ..SessionDefaults::default()
        }),
        agents: Some(AgentsConfig {
            enabled: Some(vec![kind]),
            default: Some(kind),
            ..AgentsConfig::default()
        }),
        preferences: Some(Preferences {
            message_reply: Some(MessageReplyMode::Text),
            message_reply_migrated: Some(true),
            ..Preferences::default()
        }),
        ..ProfileConfig::default()
    }
}

fn inbound_message(provider: &str, run_id: &str, text: String) -> InboundMessage {
    serde_json::from_value(json!({
        "message_id": format!("om_real_{provider}_{run_id}"),
        "chat_id": format!("oc_real_{provider}_{run_id}"),
        "chat_type": "p2p",
        "sender_id": "ou_real_smoke",
        "sender": { "open_id": "ou_real_smoke", "sender_type": "user" },
        "text": text,
    }))
    .expect("inbound message fixture")
}

fn captured_texts(platform: &TestPlatform) -> String {
    let mut text = String::new();
    for (_, body) in platform.sent_text.lock().unwrap().iter() {
        text.push_str(body);
        text.push('\n');
    }
    for (_, body) in platform.reply_text.lock().unwrap().iter() {
        text.push_str(body);
        text.push('\n');
    }
    text
}

async fn wait_for_reply(
    harness: &RuntimeHarness,
    platform: &TestPlatform,
    marker: &str,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        let text = captured_texts(platform);
        let outbox = harness.delivered_outbox();
        if text.contains(marker)
            || outbox
                .iter()
                .any(|entry| entry.payload.to_string().contains(marker))
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for `{marker}`; captured platform output:\n{text}\noutbox: {outbox:?}"
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn run_provider(kind: AgentKind, provider: &str) -> Result<(), String> {
    let temp = tempfile::tempdir().map_err(|error| format!("tempdir: {error}"))?;
    let binary = binary_for(kind, provider);
    let profile = profile_for(kind, provider);
    let runtime = Arc::new(DriverAgentRuntime::with_default_registry(
        profile.clone(),
        BTreeMap::from([(kind, binary.clone())]),
    ));
    let platform = Arc::new(TestPlatform::new());
    let harness = build_runtime_harness(temp.path(), profile, runtime, platform.clone());
    let marker = format!("BRIDGE-{}-OK", provider.to_ascii_uppercase());
    let message = inbound_message(
        provider,
        &std::process::id().to_string(),
        format!("Reply with exactly {marker}. Do not call tools."),
    );
    harness.core.handle_message(message).await;
    let result = wait_for_reply(&harness, &platform, &marker).await;
    harness.core.shutdown_agents().await;
    result
}

#[tokio::test]
#[ignore = "requires real provider CLIs and LARKLINE_REAL_TESTS=1"]
async fn real_provider_through_core_runtime_roundtrip() {
    for (kind, provider) in selected_providers() {
        run_provider(kind, provider)
            .await
            .unwrap_or_else(|error| panic!("real runtime smoke `{provider}` failed: {error}"));
        eprintln!("real runtime smoke `{provider}` passed");
    }
}
