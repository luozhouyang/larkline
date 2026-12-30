//! Custom ACP provider support: profile-defined provider definitions reach the
//! generic ACP driver, capability overrides, environment prefixes and
//! `session/list` history.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use larkline_agent::DriverAgentRuntime;
use larkline_contract::ports::agent::AgentRuntime;
use larkline_contract::ports::agent_driver::DriverContext;
use larkline_kernel::config::{CapabilityOverrides, ProfileConfig};
use larkline_kernel::domain::{
    CapabilitySupport, ConversationScopeId, ProfileId, ProviderId, SessionId, WorkspaceId,
};
use larkline_kernel::provider_catalog::ProviderCatalog;

fn script_binary(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).expect("write script");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn demo_acp_script(env_log: &Path) -> String {
    format!(
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "demo-acp 1.0.0"; exit 0; fi
printf 'DEMO_TOKEN=%s\n' "${{DEMO_TOKEN-unset}}" > "{env_log}"
printf 'SECRET=%s\n' "${{LARKLINE_CALLBACK_SECRET-unset}}" >> "{env_log}"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n -e 's/.*"id":\("[^"]*"\).*/\1/p' -e 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  case "$method" in
    initialize)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":false,"promptCapabilities":{{"image":false,"embeddedContext":false}},"sessionCapabilities":{{"list":{{}}}}}},"authMethods":[],"agentInfo":{{"name":"Demo ACP","version":"1.0.0"}}}}}}\n' "$id"
      ;;
    session/list)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessions":[{{"sessionId":"sess-1","cwd":"/tmp","title":"Demo session","updatedAt":"2026-01-02T03:04:05Z"}}]}}}}\n' "$id"
      ;;
  esac
done
"#,
        env_log = env_log.display()
    )
}

fn context(cwd: &Path) -> DriverContext {
    DriverContext {
        profile_id: ProfileId::from("profile"),
        conversation_id: ConversationScopeId::from("conversation"),
        session_id: SessionId::from("session"),
        workspace_id: WorkspaceId::from("workspace"),
        cwd: cwd.to_path_buf(),
        display_locale: larkline_i18n::DisplayLocale::default(),
    }
}

#[tokio::test]
async fn custom_acp_provider_builds_driver_capabilities_history_and_env() {
    let dir = tempfile::tempdir().unwrap();
    let env_log = dir.path().join("env.log");
    let script = script_binary(dir.path(), "demo-acp", &demo_acp_script(&env_log));
    let profile: ProfileConfig = serde_json::from_value(serde_json::json!({
        "agents": {
            "enabled": ["demo-acp"],
            "providers": {
                "demo-acp": {
                    "displayName": "Demo ACP",
                    "binary": script.to_string_lossy(),
                    "args": ["--serve"],
                    "envAllowlist": ["DEMO_TOKEN"],
                    "envPrefixAllowlist": ["DEMO_"],
                    "capabilityOverrides": { "thinking": "supported", "userQuestions": true }
                }
            }
        }
    }))
    .unwrap();

    assert_eq!(profile.enabled_agents(), vec![ProviderId::new("demo-acp")]);
    assert_eq!(profile.default_agent(), ProviderId::new("demo-acp"));
    let catalog = ProviderCatalog::effective(&profile);
    assert!(catalog.unknown_references(&profile).is_empty());

    let previous_demo = std::env::var_os("DEMO_TOKEN");
    let previous_secret = std::env::var_os("LARKLINE_CALLBACK_SECRET");
    unsafe {
        std::env::set_var("DEMO_TOKEN", "demo-secret-token");
        std::env::set_var("LARKLINE_CALLBACK_SECRET", "must-not-leak");
    }
    let runtime = DriverAgentRuntime::new(
        profile,
        Default::default(),
        Arc::new(larkline_agent::default_driver_registry()),
    );
    let provider = ProviderId::new("demo-acp");
    let driver = runtime
        .driver(provider, Some(dir.path()))
        .await
        .expect("build ACP driver from custom definition");
    let descriptor = driver.describe().await.expect("describe");
    assert_eq!(descriptor.id, provider);
    assert_eq!(descriptor.display_name, "Demo ACP");
    assert_eq!(
        descriptor.transport,
        larkline_kernel::domain::AgentTransport::AcpStdio
    );

    let caps = driver
        .capabilities(&context(dir.path()))
        .await
        .expect("negotiated capabilities");
    assert!(caps.available);
    assert_eq!(caps.agent, provider);
    assert_eq!(caps.thinking, CapabilitySupport::Supported);
    assert!(caps.user_questions);
    assert!(!caps.session_resume);
    assert!(!caps.image_input);

    let env = std::fs::read_to_string(&env_log).expect("env log");
    assert!(env.contains("DEMO_TOKEN=demo-secret-token"), "{env}");
    assert!(env.contains("SECRET=unset"), "{env}");

    let sessions = runtime
        .list_sessions(provider, dir.path())
        .await
        .expect("ACP session list");
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0].id, "sess-1");
    assert_eq!(sessions[0].title.as_deref(), Some("Demo session"));
    assert_eq!(sessions[0].source.as_deref(), Some("acp:demo-acp"));
    assert!(sessions[0].updated_at.is_some());

    unsafe {
        match previous_demo {
            Some(value) => std::env::set_var("DEMO_TOKEN", value),
            None => std::env::remove_var("DEMO_TOKEN"),
        }
        match previous_secret {
            Some(value) => std::env::set_var("LARKLINE_CALLBACK_SECRET", value),
            None => std::env::remove_var("LARKLINE_CALLBACK_SECRET"),
        }
    }
}

#[tokio::test]
async fn refresh_profile_adds_new_custom_provider_without_rebuilding_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let env_log = dir.path().join("env.log");
    let script = script_binary(dir.path(), "late-acp", &demo_acp_script(&env_log));
    let runtime = DriverAgentRuntime::new(
        ProfileConfig::default(),
        Default::default(),
        Arc::new(larkline_agent::default_driver_registry()),
    );
    let provider = ProviderId::new("late-agent");
    assert!(!runtime.is_enabled(provider));

    let profile: ProfileConfig = serde_json::from_value(serde_json::json!({
        "agents": {
            "providers": {
                "late-agent": {
                    "displayName": "Late Agent",
                    "binary": script.to_string_lossy(),
                }
            }
        }
    }))
    .unwrap();
    runtime.refresh_profile(&profile);
    assert!(runtime.is_enabled(provider));
    assert!(runtime.availability(provider).await.available);
    let driver = runtime
        .driver(provider, Some(dir.path()))
        .await
        .expect("new provider builds after refresh");
    let descriptor = driver.describe().await.expect("describe");
    assert_eq!(descriptor.display_name, "Late Agent");
}

#[tokio::test]
async fn custom_native_transport_is_rejected_and_presets_enable_by_default() {
    let profile: ProfileConfig = serde_json::from_value(serde_json::json!({
        "agents": {
            "enabled": ["bad-native", "qwen"],
            "providers": {
                "bad-native": { "transport": "native_stdio", "binary": "/bin/echo" }
            }
        }
    }))
    .unwrap();
    let catalog = ProviderCatalog::effective(&profile);
    assert!(catalog.get(&ProviderId::new("bad-native")).is_none());
    // qwen is a built-in preset and is listed explicitly; it resolves to ACP.
    let qwen = catalog.get(&ProviderId::new("qwen")).expect("qwen preset");
    assert_eq!(
        qwen.transport,
        larkline_kernel::domain::AgentTransport::AcpStdio
    );
    let refs = catalog.unknown_references(&profile);
    assert!(
        refs.iter()
            .any(|r| !r.fatal && r.id.as_str() == "bad-native" && r.detail.contains("acp_stdio")),
        "{refs:?}"
    );

    let runtime = DriverAgentRuntime::new(
        ProfileConfig::default(),
        Default::default(),
        Arc::new(larkline_agent::default_driver_registry()),
    );
    // Built-in presets are enabled by default.
    assert!(runtime.is_enabled(ProviderId::new("qwen")));

    let disabled: ProfileConfig = serde_json::from_value(serde_json::json!({
        "agents": { "providers": { "qwen": { "enabled": false } } }
    }))
    .unwrap();
    let runtime = DriverAgentRuntime::new(
        disabled,
        Default::default(),
        Arc::new(larkline_agent::default_driver_registry()),
    );
    assert!(!runtime.is_enabled(ProviderId::new("qwen")));
    assert!(runtime.driver(ProviderId::new("qwen"), None).await.is_err());
}

#[test]
fn custom_provider_capability_overrides_shape_serializes_camel_case() {
    let overrides: CapabilityOverrides = serde_json::from_value(serde_json::json!({
        "sessionResume": true,
        "thinking": "experimental"
    }))
    .unwrap();
    assert_eq!(overrides.session_resume, Some(true));
    assert_eq!(overrides.thinking, Some(CapabilitySupport::Experimental));
}
