use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::{Access, Preferences, ProfileConfig, ProviderId, SecretInput, TenantBrand};
use crate::test_support::TestBridge as Bridge;
use larkline_kernel::domain::message::InboundMessage as NormalizedMessage;
use serde_json::json;

use super::*;

fn admin_profile() -> ProfileConfig {
    ProfileConfig {
        access: Some(Access {
            admins: vec!["ou_admin".into()],
            ..Access::default()
        }),
        ..ProfileConfig::default()
    }
}

fn app_admin_profile(app_id: &str) -> ProfileConfig {
    let mut profile = ProfileConfig::new(
        ProviderId::new("claude"),
        app_id,
        SecretInput::Plain("secret".into()),
        TenantBrand::Feishu,
    );
    profile.access = Some(Access {
        admins: vec!["ou_admin".into()],
        ..Access::default()
    });
    profile
}

/// No admins, no app id: the admin gate fails closed without any network.
fn plain_profile() -> ProfileConfig {
    ProfileConfig {
        access: Some(Access::default()),
        ..ProfileConfig::default()
    }
}

fn test_bridge(_root: &Path, profile: ProfileConfig) -> Arc<Bridge> {
    let root = _root;
    Bridge::new(root, profile)
}

fn fake_executable(path: &Path) {
    fs::write(path, "#!/bin/sh\nexit 0\n").expect("write fake executable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .expect("chmod fake executable");
    }
}

/// Write a root config so access-list edits have a profile to land in.
fn seed_config(_root: &Path, _profile: &ProfileConfig) {}

fn persisted_access(root: &Path) -> Access {
    crate::test_support::persisted_profile(root)
        .expect("profile")
        .access
        .expect("access")
}

fn message(chat_type: &str, chat_id: &str, sender: &str, text: &str) -> NormalizedMessage {
    serde_json::from_value(json!({
        "message_id": "om_test",
        "chat_id": chat_id,
        "chat_type": chat_type,
        "sender_id": sender,
        "sender": { "open_id": sender, "sender_type": "user" },
        "text": text,
    }))
    .expect("normalized message fixture")
}

fn group(text: &str) -> NormalizedMessage {
    message("group", "oc_1", "ou_admin", text)
}

fn p2p(text: &str) -> NormalizedMessage {
    message("p2p", "oc_1", "ou_admin", text)
}

fn with_mentions(
    mut message: NormalizedMessage,
    mentions: &[(&str, &str, bool)],
) -> NormalizedMessage {
    message.mentions = mentions
        .iter()
        .enumerate()
        .map(|(index, (id, name, is_bot))| {
            serde_json::from_value(json!({
                "key": format!("@_user_{index}"),
                "open_id": id,
                "name": name,
                "mentioned_type": if *is_bot { "bot" } else { "user" },
            }))
            .expect("mention fixture")
        })
        .collect();
    message
}

async fn dispatch(bridge: &Arc<Bridge>, message: &NormalizedMessage, text: &str) -> CommandOutcome {
    let command = text.split_whitespace().next().expect("command");
    let args = text.get(command.len()..).unwrap_or_default().trim();
    handle(&bridge.core, message, command, args)
        .await
        .unwrap_or_else(|| panic!("command belongs to this module: {text}"))
}

/// Every admin-only command answers with the shared denial reply.
async fn assert_admin_denied(root: &Path, text: &str) {
    let bridge = test_bridge(root, plain_profile());
    let message = message("group", "oc_1", "ou_visitor", text);
    let outcome = dispatch(&bridge, &message, text).await;
    assert_eq!(
        outcome.reply,
        larkline_i18n::Localizer::zh().t(crate::commands::ADMIN_DENIED_KEY, &[])
    );
    assert_eq!(outcome.effect, CommandEffect::None);
}

mod admin_route;
mod agent;
mod ops;
mod parser;
mod plan;
mod session_basic;
mod state_maintenance;
mod surface;
mod tasks_catalog;
mod ui_i18n;
mod wizard;

use async_trait::async_trait;

use crate::test_support::TestAgentAdapter;
use larkline_contract::ports::agent::{AgentError, AgentRuntimeSnapshot, AgentSessionSummary};
use larkline_kernel::domain::ConfigOption;
use larkline_kernel::domain::capabilities::{
    AgentAvailability, AgentCapabilities, default_option, option, static_capabilities,
};

struct FakeOpenCodeAdapter {
    sessions: Vec<AgentSessionSummary>,
    list_error: Option<String>,
    snapshot: AgentRuntimeSnapshot,
}

#[async_trait]
impl TestAgentAdapter for FakeOpenCodeAdapter {
    fn kind(&self) -> ProviderId {
        ProviderId::new("opencode")
    }

    async fn availability(&self) -> AgentAvailability {
        AgentAvailability::available(PathBuf::from("/fake/opencode"))
    }

    async fn capabilities(
        &self,
        _project: Option<&Path>,
        locale: larkline_i18n::Localizer,
    ) -> AgentCapabilities {
        let mut capabilities = static_capabilities(ProviderId::new("opencode"), locale);
        capabilities.models = vec![default_option(locale), option("p/m2", "Model 2")];
        capabilities.efforts = vec![default_option(locale), option("high", "High")];
        capabilities
    }

    async fn list_sessions(&self, _cwd: &Path) -> Result<Vec<AgentSessionSummary>, AgentError> {
        if let Some(error) = self.list_error.as_deref() {
            return Err(AgentError::new(error.to_string()));
        }
        Ok(self.sessions.clone())
    }

    fn runtime_snapshot(
        &self,
        _project: Option<&Path>,
        _session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        self.snapshot.clone()
    }
}

fn fake_summary(id: &str, title: Option<&str>, updated_at: Option<i64>) -> AgentSessionSummary {
    fake_summary_with_source(id, title, updated_at, Some("opencode"))
}

fn fake_summary_with_source(
    id: &str,
    title: Option<&str>,
    updated_at: Option<i64>,
    source: Option<&str>,
) -> AgentSessionSummary {
    AgentSessionSummary {
        id: id.to_string(),
        title: title.map(str::to_string),
        updated_at,
        source: source.map(str::to_string),
    }
}

fn fake_runtime_snapshot(running: bool) -> AgentRuntimeSnapshot {
    AgentRuntimeSnapshot {
        runtime_started: Some(running),
        version: Some("opencode test 1.2.3".into()),
        transport: Some(larkline_kernel::domain::AgentTransport::AcpStdio),
        current_model: Some("p/m2".into()),
        current_effort: Some("high".into()),
        config_options: vec![
            ConfigOption {
                id: "model".into(),
                name: "Model".into(),
                current: Some("p/m2".into()),
                choices: Vec::new(),
            },
            ConfigOption {
                id: "effort".into(),
                name: "Effort".into(),
                current: Some("high".into()),
                choices: Vec::new(),
            },
        ],
        ..Default::default()
    }
}
