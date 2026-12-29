//! Opt-in real-provider validation of the chat command surface.
//!
//! Skipped by default. The provider must already be configured for its ACP
//! runtime (for example through the temporary config dirs created by
//! `scripts/real-agent-check.sh`).
//!
//! ```text
//! LARKLINE_REAL_TESTS=1 \
//! LARKLINE_REAL_PROVIDER=qwen \
//! LARKLINE_REAL_QWEN_MODEL=opencode-go/iceman-contributor-free \
//! cargo test -p larkline-cli --test real_agent_commands -- --ignored --nocapture
//! ```

#![cfg(unix)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use larkline_agent::{DriverAgentRuntime, resolve_executable};
use larkline_core::commands::{self, CommandEffect};
use larkline_core::test_support::{RuntimeHarness, TestPlatform, build_runtime_harness};
use larkline_kernel::config::{
    Access, AgentsConfig, MessageReplyMode, Preferences, ProfileConfig, ProviderId, SessionDefaults,
};
use larkline_kernel::domain::message::InboundMessage;
use serde_json::json;

const SCENARIO_TIMEOUT: Duration = Duration::from_secs(120);
const SENDER: &str = "ou_real_commands";

fn env_name(provider: &str, suffix: &str) -> String {
    format!(
        "LARKLINE_REAL_{}_{}",
        provider.to_ascii_uppercase().replace('-', "_"),
        suffix
    )
}

fn inbound(chat: &str, suffix: &str, text: &str) -> InboundMessage {
    serde_json::from_value(json!({
        "message_id": format!("om_real_cmd_{suffix}"),
        "chat_id": chat,
        "chat_type": "p2p",
        "sender_id": SENDER,
        "sender": { "open_id": SENDER, "sender_type": "user" },
        "text": text,
    }))
    .expect("inbound message fixture")
}

fn captured_text(platform: &TestPlatform, harness: &RuntimeHarness) -> String {
    let mut text = String::new();
    for (_, body) in platform.sent_text.lock().unwrap().iter() {
        text.push_str(body);
        text.push('\n');
    }
    for (_, body) in platform.reply_text.lock().unwrap().iter() {
        text.push_str(body);
        text.push('\n');
    }
    for entry in harness.delivered_outbox() {
        text.push_str(&entry.payload.to_string());
        text.push('\n');
    }
    text
}

async fn wait_for_text(harness: &RuntimeHarness, platform: &TestPlatform, needle: &str) {
    let deadline = tokio::time::Instant::now() + SCENARIO_TIMEOUT;
    loop {
        if captured_text(platform, harness).contains(needle) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for `{needle}`; platform:\n{}\noutbox: {:?}",
            captured_text(platform, harness),
            harness.delivered_outbox()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn command(
    harness: &RuntimeHarness,
    chat: &str,
    suffix: &str,
    verb: &str,
    args: &str,
) -> commands::CommandOutcome {
    let message = inbound(chat, suffix, &format!("{verb} {args}"));
    commands::handle(&harness.core, &message, verb, args)
        .await
        .unwrap_or_else(|| panic!("`{verb}` is not owned by the command module"))
}

#[tokio::test]
#[ignore = "requires a configured real provider and LARKLINE_REAL_TESTS=1"]
async fn real_provider_command_surface() {
    if std::env::var("LARKLINE_REAL_TESTS").as_deref() != Ok("1") {
        eprintln!("skipping real command surface: set LARKLINE_REAL_TESTS=1 to enable");
        return;
    }
    let provider_name = std::env::var("LARKLINE_REAL_PROVIDER").expect("LARKLINE_REAL_PROVIDER");
    let provider_name = provider_name.trim().to_ascii_lowercase();
    let provider = ProviderId::new(provider_name.clone());
    let model_key = env_name(&provider_name, "MODEL");
    let model = std::env::var(&model_key).unwrap_or_else(|_| panic!("missing {model_key}"));
    let bin_key = env_name(&provider_name, "BIN");
    let binary_command = std::env::var(&bin_key)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| provider.binary_name().to_string());
    let binary = resolve_executable(&binary_command)
        .unwrap_or_else(|error| panic!("cannot resolve `{binary_command}`: {error}"))
        .path;

    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let profile = ProfileConfig {
        agent_kind: provider,
        defaults: Some(SessionDefaults {
            agent: Some(provider),
            model: Some(model),
            ..SessionDefaults::default()
        }),
        agents: Some(AgentsConfig {
            enabled: Some(vec![provider]),
            default: Some(provider),
            ..AgentsConfig::default()
        }),
        preferences: Some(Preferences {
            message_reply: Some(MessageReplyMode::Text),
            message_reply_migrated: Some(true),
            ..Preferences::default()
        }),
        access: Some(Access {
            admins: vec![SENDER.to_string()],
            ..Access::default()
        }),
        ..ProfileConfig::default()
    };
    let runtime = Arc::new(DriverAgentRuntime::with_default_registry(
        profile.clone(),
        BTreeMap::from([(provider, binary)]),
    ));
    let platform = Arc::new(TestPlatform::new());
    let harness = build_runtime_harness(temp.path(), profile, runtime, platform.clone());
    let chat = format!("oc_real_commands_{provider_name}");

    harness
        .core
        .handle_message(inbound(
            &chat,
            "turn",
            "Reply with exactly REAL-COMMAND-OK. Do not call tools.",
        ))
        .await;
    wait_for_text(&harness, &platform, "REAL-COMMAND-OK").await;

    let listed = command(&harness, &chat, "commands", "/commands", "").await;
    assert!(
        !listed.reply.trim().is_empty(),
        "`/commands` returned an empty reply"
    );

    let model_outcome = command(&harness, &chat, "model", "/model", "").await;
    assert!(
        !model_outcome.reply.trim().is_empty(),
        "`/model` returned an empty reply"
    );

    let provider_outcome = command(
        &harness,
        &chat,
        "providers",
        "/providers",
        &format!("show {provider_name}"),
    )
    .await;
    assert!(
        provider_outcome.reply.contains(&provider_name),
        "`/providers show` did not mention `{provider_name}`: {}",
        provider_outcome.reply
    );

    for (suffix, verb) in [
        ("skills", "/skills"),
        ("mcp", "/mcp"),
        ("memory", "/memory"),
    ] {
        let outcome = command(&harness, &chat, suffix, verb, "").await;
        assert!(
            !outcome.reply.trim().is_empty(),
            "`{verb}` returned an empty reply"
        );
    }

    let resume_list = command(&harness, &chat, "resume-list", "/resume", "list").await;
    assert!(
        matches!(resume_list.effect, CommandEffect::None),
        "`/resume list` must not apply a session: {:?}",
        resume_list.effect
    );
    assert!(
        !resume_list.reply.trim().is_empty(),
        "`/resume list` returned an empty reply"
    );

    let plan_on = command(&harness, &chat, "plan-on", "/plan", "on").await;
    assert!(
        matches!(
            plan_on.effect,
            CommandEffect::PlanModeChanged { enabled: true, .. }
        ),
        "`/plan on` did not persist plan mode: {:?} ({})",
        plan_on.effect,
        plan_on.reply
    );
    let plan_off = command(&harness, &chat, "plan-off", "/plan", "off").await;
    assert!(
        matches!(
            plan_off.effect,
            CommandEffect::PlanModeChanged { enabled: false, .. }
        ),
        "`/plan off` did not clear plan mode: {:?} ({})",
        plan_off.effect,
        plan_off.reply
    );

    let cleared = command(&harness, &chat, "clear", "/clear", "").await;
    assert!(
        matches!(cleared.effect, CommandEffect::SessionReset { .. }),
        "`/clear` did not reset the session: {:?} ({})",
        cleared.effect,
        cleared.reply
    );

    harness.core.shutdown_agents().await;
    eprintln!("real provider `{provider_name}` command surface passed");
}
