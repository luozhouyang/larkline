//! Opt-in integration scenarios through CoreRuntime + real provider + fake Lark.
//!
//! Skipped by default. Run with:
//! `LARKLINE_REAL_TESTS=1 LARKLINE_REAL_PROVIDER=opencode cargo test -p larkline-cli --test real_agent_runtime -- --ignored --nocapture`
//!
//! Runtime scenarios: `smoke` (default), `permission`, `cancel`, `resume`, or
//! `all` (also accepts `runtime`). Optional model overrides use
//! `LARKLINE_REAL_<PROVIDER>_MODEL`; binary overrides use
//! `LARKLINE_REAL_<PROVIDER>_BIN`.

#![cfg(unix)]

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use larkline_agent::{DriverAgentRuntime, resolve_executable};
use larkline_contract::model::action::{CardActionEvent, CardActionOperator, CardActionPayload};
use larkline_contract::ports::durable::InteractionRepository;
use larkline_core::test_support::{
    RuntimeHarness, TestDurableStore, TestPlatform, TestSessionHandle,
    build_runtime_harness_with_store_and_sessions,
};
use larkline_kernel::config::{
    AgentsConfig, MessageReplyMode, Preferences, ProfileConfig, ProviderId, SessionDefaults,
};
use larkline_kernel::domain::interaction::permission_action;
use larkline_kernel::domain::message::InboundMessage;
use larkline_kernel::domain::{InteractionPayload, PendingInteraction, PermissionOptionKind};
use serde_json::json;

const SCENARIO_TIMEOUT: Duration = Duration::from_secs(120);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeScenario {
    Smoke,
    Permission,
    Cancel,
    Resume,
}

impl RuntimeScenario {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "smoke" | "roundtrip" => Ok(Self::Smoke),
            "permission" | "permissions" => Ok(Self::Permission),
            "cancel" | "stop" => Ok(Self::Cancel),
            "resume" | "restart" => Ok(Self::Resume),
            other => Err(format!("unknown runtime scenario `{other}`")),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Smoke => "smoke",
            Self::Permission => "permission",
            Self::Cancel => "cancel",
            Self::Resume => "resume",
        }
    }
}

fn selected_providers() -> Vec<(ProviderId, &'static str)> {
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
            "claude" => Some((ProviderId::new("claude"), "claude")),
            "codex" => Some((ProviderId::new("codex"), "codex")),
            "opencode" => Some((ProviderId::new("opencode"), "opencode")),
            "pi" => Some((ProviderId::new("pi"), "pi")),
            "omp" => Some((ProviderId::new("omp"), "omp")),
            "" => None,
            other => panic!("unknown provider `{other}`"),
        };
        if let Some(kind) = kind {
            providers.push(kind);
        }
    }
    providers
}

fn runtime_scenarios() -> Vec<RuntimeScenario> {
    let raw = std::env::var("LARKLINE_REAL_RUNTIME_SCENARIO")
        .ok()
        .or_else(|| std::env::var("LARKLINE_REAL_AGENT_SCENARIO").ok())
        .unwrap_or_else(|| "smoke".into());
    if raw.trim().eq_ignore_ascii_case("all") || raw.trim().eq_ignore_ascii_case("runtime") {
        return vec![
            RuntimeScenario::Smoke,
            RuntimeScenario::Permission,
            RuntimeScenario::Cancel,
            RuntimeScenario::Resume,
        ];
    }
    let mut scenarios = Vec::new();
    for item in raw.split(',') {
        if item.trim().is_empty() {
            continue;
        }
        match RuntimeScenario::parse(item) {
            Ok(scenario) => {
                if !scenarios.contains(&scenario) {
                    scenarios.push(scenario);
                }
            }
            Err(error) => panic!("{error}"),
        }
    }
    if scenarios.is_empty() {
        scenarios.push(RuntimeScenario::Smoke);
    }
    scenarios
}

fn binary_for(kind: ProviderId, provider: &str) -> PathBuf {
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

fn model_for(kind: ProviderId, provider: &str) -> Option<String> {
    std::env::var(format!(
        "LARKLINE_REAL_{}_MODEL",
        provider.to_ascii_uppercase()
    ))
    .ok()
    .filter(|value| !value.trim().is_empty())
    .or_else(|| match kind.as_str() {
        "claude" | "codex" => None,
        "opencode" => Some("opencode/deepseek-v4.1-flash-free".to_string()),
        "pi" | "omp" => Some("opencode-go/deepseek-v4.1-flash".to_string()),
        _ => None,
    })
}

fn profile_for(kind: ProviderId, provider: &str) -> ProfileConfig {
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

struct ProviderSetup {
    temp: tempfile::TempDir,
    workspace: PathBuf,
    kind: ProviderId,
    provider: &'static str,
    profile: ProfileConfig,
    binary: PathBuf,
}

impl ProviderSetup {
    fn new(kind: ProviderId, provider: &'static str) -> Result<Self, String> {
        let temp = tempfile::tempdir().map_err(|error| format!("tempdir: {error}"))?;
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace)
            .map_err(|error| format!("create workspace: {error}"))?;
        Ok(Self {
            profile: profile_for(kind, provider),
            binary: binary_for(kind, provider),
            temp,
            workspace,
            kind,
            provider,
        })
    }

    fn harness(
        &self,
        durable: Arc<TestDurableStore>,
        sessions: TestSessionHandle,
    ) -> Arc<RuntimeHarness> {
        let runtime = Arc::new(DriverAgentRuntime::with_default_registry(
            self.profile.clone(),
            BTreeMap::from([(self.kind, self.binary.clone())]),
        ));
        let platform = Arc::new(TestPlatform::new());
        build_runtime_harness_with_store_and_sessions(
            self.temp.path(),
            self.profile.clone(),
            runtime,
            platform,
            durable,
            sessions,
        )
    }
}

fn inbound_message(provider: &str, chat_id: &str, suffix: &str, text: String) -> InboundMessage {
    serde_json::from_value(json!({
        "message_id": format!("om_real_{provider}_{suffix}"),
        "chat_id": chat_id,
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

fn reply_present(harness: &RuntimeHarness, platform: &TestPlatform, marker: &str) -> bool {
    captured_texts(platform).contains(marker)
        || harness
            .delivered_outbox()
            .iter()
            .any(|entry| entry.payload.to_string().contains(marker))
}

async fn wait_for_reply(
    harness: &RuntimeHarness,
    platform: &TestPlatform,
    marker: &str,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + SCENARIO_TIMEOUT;
    loop {
        if reply_present(harness, platform, marker) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for `{marker}`; captured platform output:\n{}\noutbox: {:?}",
                captured_texts(platform),
                harness.delivered_outbox()
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_for_captured_text(
    platform: &TestPlatform,
    needle: &str,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if captured_texts(platform).contains(needle) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for `{needle}`; captured platform output:\n{}",
                captured_texts(platform)
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn pending_permission(
    harness: &RuntimeHarness,
) -> Result<Option<PendingInteraction>, String> {
    let pending = InteractionRepository::list_pending(&*harness.durable)
        .await
        .map_err(|error| format!("list pending interactions: {error}"))?;
    Ok(pending
        .into_iter()
        .find(|interaction| matches!(interaction.payload, InteractionPayload::Permission(_))))
}

async fn click_permission(
    harness: &RuntimeHarness,
    scope: &str,
    interaction: &PendingInteraction,
) -> Result<(), String> {
    let InteractionPayload::Permission(request) = &interaction.payload else {
        return Err("pending interaction is not a permission request".to_string());
    };
    let option_index = request
        .options
        .iter()
        .position(|option| option.kind == PermissionOptionKind::AllowOnce)
        .ok_or_else(|| {
            format!(
                "permission request `{}` has no AllowOnce option: {:?}",
                request.id,
                request
                    .options
                    .iter()
                    .map(|option| option.kind)
                    .collect::<Vec<_>>()
            )
        })?;
    let run_id = harness
        .core
        .active_run_id_for_scope(scope)
        .ok_or_else(|| "active run disappeared before permission click".to_string())?;
    let operator = "ou_real_smoke";
    let interaction_id = interaction.id.to_string();
    let action = permission_action(option_index, run_id, &interaction_id, operator);
    let token = harness.core.callback_token_for(scope, &action);
    let value = json!({
        "__bridge_cb": true,
        "action": action,
        "scope": scope,
        "token": token,
        "request_id": interaction_id,
        "operator": operator,
        "run_id": run_id,
        "option_index": option_index as u64,
    });
    let event = CardActionEvent {
        operator: CardActionOperator {
            open_id: Some(operator.to_string()),
            user_id: Some(operator.to_string()),
            ..Default::default()
        },
        action: CardActionPayload {
            value: value.clone(),
            form_value: None,
            raw: value,
        },
        card_context: None,
        raw: serde_json::Value::Null,
    };
    let status = harness
        .core
        .handle_card_action(&event)
        .await
        .ok_or_else(|| "permission card action was not handled".to_string())?;
    if !status.contains("已收到") {
        return Err(format!("permission card action rejected: {status}"));
    }
    Ok(())
}

async fn run_smoke(setup: &ProviderSetup) -> Result<(), String> {
    let harness = setup.harness(
        Arc::new(TestDurableStore::default()),
        TestSessionHandle::new(),
    );
    let chat = format!("oc_real_{}_smoke", setup.provider);
    let marker = format!("BRIDGE-{}-OK", setup.provider.to_ascii_uppercase());
    harness
        .core
        .handle_message(inbound_message(
            setup.provider,
            &chat,
            "smoke",
            format!("Reply with exactly {marker}. Do not call tools."),
        ))
        .await;
    let result = wait_for_reply(&harness, &harness.platform, &marker).await;
    harness.core.shutdown_agents().await;
    result
}

async fn run_permission(setup: &ProviderSetup) -> Result<(), String> {
    let harness = setup.harness(
        Arc::new(TestDurableStore::default()),
        TestSessionHandle::new(),
    );
    let chat = format!("oc_real_{}_permission", setup.provider);
    let file = setup.workspace.join("runtime-permission.txt");
    let prompt = format!(
        "Use the shell/bash tool to execute `printf RUNTIME-PERM > {}`. Then reply exactly PERMISSION-DONE.",
        file.display()
    );
    harness
        .core
        .handle_message(inbound_message(setup.provider, &chat, "permission", prompt))
        .await;
    let deadline = tokio::time::Instant::now() + SCENARIO_TIMEOUT;
    loop {
        if let Some(interaction) = pending_permission(&harness).await? {
            click_permission(&harness, &chat, &interaction).await?;
            break;
        }
        let file_ok = std::fs::read_to_string(&file)
            .map(|value| value.trim() == "RUNTIME-PERM")
            .unwrap_or(false);
        if file_ok && reply_present(&harness, &harness.platform, "PERMISSION-DONE") {
            eprintln!(
                "{}: permission runtime scenario finished via auto-approved workspace policy",
                setup.provider
            );
            harness.core.shutdown_agents().await;
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            let displayed = captured_texts(&harness.platform);
            harness.core.shutdown_agents().await;
            return Err(format!(
                "timed out waiting for permission card or auto-approved tool; output:\n{displayed}\noutbox: {:?}",
                harness.delivered_outbox()
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if let Err(error) = wait_for_reply(&harness, &harness.platform, "PERMISSION-DONE").await {
        harness.core.shutdown_agents().await;
        return Err(error);
    }
    let content = std::fs::read_to_string(&file).unwrap_or_default();
    if content.trim() != "RUNTIME-PERM" {
        harness.core.shutdown_agents().await;
        return Err(format!(
            "permission allowed but tool file content was `{content}`; output:\n{}",
            captured_texts(&harness.platform)
        ));
    }
    harness.core.shutdown_agents().await;
    Ok(())
}

async fn run_cancel(setup: &ProviderSetup) -> Result<(), String> {
    let harness = setup.harness(
        Arc::new(TestDurableStore::default()),
        TestSessionHandle::new(),
    );
    let chat = format!("oc_real_{}_cancel", setup.provider);
    let marker = format!(
        "RUNTIME-{}-CANCEL-SHOULD-NOT-FINISH",
        setup.provider.to_ascii_uppercase()
    );
    let prompt = format!(
        "Use the shell/bash tool to execute `sleep 30; printf {marker}`. Then reply CANCEL-DONE. Do not skip the tool."
    );
    harness
        .core
        .handle_message(inbound_message(setup.provider, &chat, "cancel", prompt))
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut responded: HashSet<String> = HashSet::new();
    loop {
        if let Some(interaction) = pending_permission(&harness).await? {
            let id = interaction.id.to_string();
            if responded.insert(id) {
                click_permission(&harness, &chat, &interaction).await?;
            }
        }
        if harness.core.active_run_id_for_scope(&chat).is_some() {
            break;
        }
        if captured_texts(&harness.platform).contains("CANCEL-DONE") {
            harness.core.shutdown_agents().await;
            return Err("cancel scenario completed before /stop could cancel it".to_string());
        }
        if tokio::time::Instant::now() >= deadline {
            harness.core.shutdown_agents().await;
            return Err(format!(
                "timed out waiting for active cancel run; output:\n{}",
                captured_texts(&harness.platform)
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Give the run a brief moment to enter provider/tool execution while
    // resolving any permission prompt that appears.
    let grace = tokio::time::Instant::now() + Duration::from_millis(1500);
    while tokio::time::Instant::now() < grace {
        if let Some(interaction) = pending_permission(&harness).await? {
            let id = interaction.id.to_string();
            if responded.insert(id) {
                click_permission(&harness, &chat, &interaction).await?;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if harness.core.active_run_id_for_scope(&chat).is_none() {
        harness.core.shutdown_agents().await;
        return Err(format!(
            "run ended before /stop; output:\n{}",
            captured_texts(&harness.platform)
        ));
    }
    harness
        .core
        .handle_message(inbound_message(
            setup.provider,
            &chat,
            "cancel-stop",
            "/stop".to_string(),
        ))
        .await;
    if let Err(error) =
        wait_for_captured_text(&harness.platform, "已停止当前任务", Duration::from_secs(10)).await
    {
        harness.core.shutdown_agents().await;
        return Err(error);
    }
    let stop_deadline = tokio::time::Instant::now() + CANCEL_TIMEOUT;
    while harness.core.active_run_id_for_scope(&chat).is_some() {
        if tokio::time::Instant::now() >= stop_deadline {
            harness.core.shutdown_agents().await;
            return Err(format!(
                "active run did not stop after /stop; output:\n{}",
                captured_texts(&harness.platform)
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    if reply_present(&harness, &harness.platform, &marker)
        || captured_texts(&harness.platform).contains("CANCEL-DONE")
    {
        harness.core.shutdown_agents().await;
        return Err(format!(
            "cancelled run still produced completion output; output:\n{}",
            captured_texts(&harness.platform)
        ));
    }
    harness.core.shutdown_agents().await;
    Ok(())
}

async fn wait_for_session_binding(
    harness: &RuntimeHarness,
    chat: &str,
    kind: ProviderId,
    cwd: &str,
) -> Result<String, String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(session_id) = harness
            .sessions
            .lock()
            .await
            .resume_for_agent(chat, kind, cwd)
            .map(str::to_string)
        {
            return Ok(session_id);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for session binding for kind={kind:?} cwd={cwd}"
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_for_card_containing(
    platform: &TestPlatform,
    needle: &str,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let found = platform
            .sent_card_values
            .lock()
            .unwrap()
            .iter()
            .filter_map(|value| serde_json::to_string(value).ok())
            .any(|card| card.contains(needle));
        if found {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for card containing `{needle}`; cards: {:?}",
                platform.sent_card_values.lock().unwrap()
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn run_resume(setup: &ProviderSetup) -> Result<(), String> {
    let durable = Arc::new(TestDurableStore::default());
    let chat = format!("oc_real_{}_resume", setup.provider);
    let codeword = format!("RUNTIME-{}-RESUME-OK", setup.provider.to_ascii_uppercase());
    let cwd_text = setup.workspace.to_string_lossy().into_owned();

    let harness1 = setup.harness(Arc::clone(&durable), TestSessionHandle::new());
    harness1
        .core
        .handle_message(inbound_message(
            setup.provider,
            &chat,
            "resume-one",
            format!(
                "Remember this codeword for my next message: {codeword}. Reply exactly READY. Do not call tools."
            ),
        ))
        .await;
    let first = wait_for_reply(&harness1, &harness1.platform, "READY").await;
    let native_id = wait_for_session_binding(&harness1, &chat, setup.kind, &cwd_text).await;
    harness1.core.shutdown_agents().await;
    first?;
    let native_id = native_id?;

    // Start a fresh bridge session store (simulating a new bridge/chat scope)
    // and exercise the explicit `/resume` command plus native history listing.
    let harness2 = setup.harness(durable, TestSessionHandle::new());
    harness2
        .core
        .handle_message(inbound_message(
            setup.provider,
            &chat,
            "resume-list",
            "/resume".to_string(),
        ))
        .await;
    wait_for_card_containing(&harness2.platform, &native_id, Duration::from_secs(10)).await?;

    let listed = harness2
        .core
        .agent_registry()
        .list_sessions(setup.kind, &setup.workspace)
        .await
        .map_err(|error| format!("/resume native history listing failed: {error}"))?;
    if !listed.iter().any(|session| session.id == native_id) {
        harness2.core.shutdown_agents().await;
        return Err(format!(
            "native history did not list `{native_id}` for cwd `{cwd_text}`; got {:?}",
            listed
                .iter()
                .map(|session| (&session.id, &session.source))
                .collect::<Vec<_>>()
        ));
    }

    harness2
        .core
        .handle_message(inbound_message(
            setup.provider,
            &chat,
            "resume-use",
            format!("/resume use {native_id}"),
        ))
        .await;
    let bound = harness2
        .sessions
        .lock()
        .await
        .resume_for_agent(&chat, setup.kind, &cwd_text)
        .map(str::to_string);
    if bound.as_deref() != Some(native_id.as_str()) {
        harness2.core.shutdown_agents().await;
        return Err(format!(
            "/resume use did not bind `{native_id}` (bound: {bound:?})"
        ));
    }

    harness2
        .core
        .handle_message(inbound_message(
            setup.provider,
            &chat,
            "resume-two",
            "Reply with exactly the codeword I gave you in my previous message. Do not call tools."
                .to_string(),
        ))
        .await;
    let second = wait_for_reply(&harness2, &harness2.platform, &codeword).await;
    if let Err(error) = second {
        harness2.core.shutdown_agents().await;
        return Err(format!(
            "explicit /resume did not restore context (expected `{codeword}`): {error}"
        ));
    }
    harness2.core.shutdown_agents().await;
    Ok(())
}

async fn run_provider(
    kind: ProviderId,
    provider: &'static str,
    scenario: RuntimeScenario,
) -> Result<(), String> {
    let setup = ProviderSetup::new(kind, provider)?;
    match scenario {
        RuntimeScenario::Smoke => run_smoke(&setup).await,
        RuntimeScenario::Permission => run_permission(&setup).await,
        RuntimeScenario::Cancel => run_cancel(&setup).await,
        RuntimeScenario::Resume => run_resume(&setup).await,
    }
}

#[tokio::test]
#[ignore = "requires real provider CLIs and LARKLINE_REAL_TESTS=1"]
async fn real_provider_through_core_runtime_roundtrip() {
    let scenarios = runtime_scenarios();
    for (kind, provider) in selected_providers() {
        for scenario in &scenarios {
            run_provider(kind, provider, *scenario)
                .await
                .unwrap_or_else(|error| {
                    panic!(
                        "real runtime scenario `{}` for `{provider}` failed: {error}",
                        scenario.name()
                    )
                });
            eprintln!(
                "real runtime smoke `{provider}` scenario `{}` passed",
                scenario.name()
            );
        }
    }
}
