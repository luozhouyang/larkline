//! Configuration schema.
//!
//! The TypeScript bridge owns a fairly large schema and several normalizers.
//! The Rust port types only the fields it actively reads and keeps everything
//! else in a `flatten`ed `extra` map, so:
//!
//! 1. reading an existing `config.json` never loses fields;
//! 2. writing it back preserves settings the Rust binary does not use yet;
//! 3. both implementations can be run side by side during the migration.
//!
//! Anything that later needs first-class handling graduates from `extra` into
//! a typed field.

use std::collections::BTreeMap;

use larkline_i18n::DisplayLocale;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Current root config schema version (`config.json.schemaVersion`).
pub const SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TenantBrand {
    #[default]
    Feishu,
    Lark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    #[default]
    Claude,
    Codex,
    Opencode,
    Pi,
    Omp,
}

impl AgentKind {
    /// All supported providers.
    pub const ALL: [AgentKind; 5] = [
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Opencode,
        AgentKind::Pi,
        AgentKind::Omp,
    ];
    /// Providers enabled when a profile has no explicit `agents.enabled`
    /// list.
    pub const DEFAULT_ENABLED: [AgentKind; 5] = [
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Opencode,
        AgentKind::Pi,
        AgentKind::Omp,
    ];

    pub fn binary_name(self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
            AgentKind::Opencode => "opencode",
            AgentKind::Pi => "pi",
            AgentKind::Omp => "omp",
        }
    }

    pub fn provider_id(self) -> &'static str {
        self.binary_name()
    }

    pub fn from_provider_id(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "claude" => Some(AgentKind::Claude),
            "codex" => Some(AgentKind::Codex),
            "opencode" | "open-code" => Some(AgentKind::Opencode),
            "pi" | "pi-coding-agent" => Some(AgentKind::Pi),
            "omp" | "oh-my-pi" => Some(AgentKind::Omp),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            AgentKind::Claude => "Claude Code",
            AgentKind::Codex => "Codex",
            AgentKind::Opencode => "OpenCode",
            AgentKind::Pi => "Pi Coding Agent",
            AgentKind::Omp => "Oh My Pi",
        }
    }

    /// Default transport for this provider. Claude, Codex and Pi use native
    /// transports; OpenCode and OMP use ACP (OMP can still opt into its
    /// legacy native transport via provider config).
    pub fn default_transport(self) -> crate::domain::runtime::AgentTransport {
        use crate::domain::runtime::AgentTransport;
        match self {
            AgentKind::Claude | AgentKind::Codex => AgentTransport::NativeStdio,
            AgentKind::Opencode | AgentKind::Omp => AgentTransport::AcpStdio,
            AgentKind::Pi => AgentTransport::NativeJsonRpc,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProfileMode {
    #[default]
    Personal,
    Team,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageReplyMode {
    Card,
    #[default]
    Markdown,
    Text,
}

/// Whether a run publishes a chain-of-thought (COT) process message.
///
/// Mirrors `CotMessagesMode` in `src/config/schema.ts`. The legacy values
/// (`on`, `simple`) are accepted by [`deserialize_cot_messages`] and collapse
/// onto [`CotMessagesMode::Detailed`] / [`CotMessagesMode::Brief`], exactly
/// like `getCotMessages` in TypeScript.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CotMessagesMode {
    #[default]
    Off,
    Brief,
    Detailed,
}

impl CotMessagesMode {
    /// Whether the mode publishes anything at all (TS `cotMessages !== 'off'`).
    pub fn is_enabled(self) -> bool {
        self != Self::Off
    }
}

/// Deserialize `preferences.cotMessages`, accepting the legacy TypeScript
/// values `on` (detailed) and `simple` (brief).
///
/// A typed enum alone would reject those strings and fail the *whole* profile
/// load, so the coercion happens here rather than surfacing as a parse error.
fn deserialize_cot_messages<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<CotMessagesMode>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as DeError;

    let raw = Option::<String>::deserialize(deserializer)?;
    raw.map(|value| match value.as_str() {
        "off" => Ok(CotMessagesMode::Off),
        "brief" | "simple" => Ok(CotMessagesMode::Brief),
        "detailed" | "on" => Ok(CotMessagesMode::Detailed),
        other => Err(DeError::unknown_variant(
            other,
            &["off", "brief", "simple", "detailed", "on"],
        )),
    })
    .transpose()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningDisplay {
    #[default]
    Auto,
    Off,
    Inline,
    Bubble,
}

/// A pointer to a secret stored outside `config.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretRef {
    pub source: SecretSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecretSource {
    Env,
    File,
    Exec,
}

/// A secret field is either a literal string (possibly a `${VAR}` template)
/// or a reference. The untagged representation matches the JSON both ways.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SecretInput {
    Plain(String),
    Reference(SecretRef),
}

impl SecretInput {
    pub fn is_set(&self) -> bool {
        match self {
            SecretInput::Plain(value) => !value.is_empty(),
            SecretInput::Reference(reference) => !reference.id.is_empty(),
        }
    }

    pub fn as_reference(&self) -> Option<&SecretRef> {
        match self {
            SecretInput::Reference(reference) => Some(reference),
            SecretInput::Plain(_) => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppCredentials {
    pub id: String,
    pub secret: SecretInput,
    #[serde(default)]
    pub tenant: TenantBrand,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Accounts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<AppCredentials>,
}

/// How startup recovery handles a crash window where a terminal event was
/// persisted before turn/outbox finalization completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryPolicy {
    /// Park every such turn in Unknown (never replay).
    MarkUnknown,
    /// Reconcile safe outcomes: failed/cancelled turns are finalized;
    /// completed turns are reconstructed only when a reconstructor returns a
    /// deterministic final outbox entry, otherwise they still become Unknown.
    #[default]
    Reconcile,
}

impl RecoveryPolicy {
    pub fn from_profile(profile: &ProfileConfig) -> Self {
        profile
            .preferences
            .as_ref()
            .and_then(|preferences| preferences.recovery_policy)
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Preferences {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_reply: Option<MessageReplyMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_reply_migrated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_tool_calls: Option<bool>,
    #[serde(
        default,
        deserialize_with = "deserialize_cot_messages",
        skip_serializing_if = "Option::is_none"
    )]
    pub cot_messages: Option<CotMessagesMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_display: Option<ReasoningDisplay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_runs: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_mention_in_group: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_stop_grace_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_idle_timeout_minutes: Option<u64>,
    /// Number of days non-critical durable events are retained. `0` disables
    /// pruning; unset uses the runtime default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_retention_days: Option<u64>,
    /// Number of days terminal agent sessions are retained before cleanup.
    /// `0` or unset disables session cleanup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_retention_days: Option<u64>,
    /// Number of days settled (sent/dead-letter) outbox audit rows are
    /// retained before cleanup. `0` or unset disables outbox pruning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outbox_audit_retention_days: Option<u64>,
    /// Number of days operator operation audit rows (outbox retries/purges and
    /// interaction cancellations) are retained before cleanup. Falls back to
    /// `outboxAuditRetentionDays` when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_operation_retention_days: Option<u64>,
    /// Number of days inbound message deduplication keys are retained.
    /// `0` or unset disables pruning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbound_dedup_retention_days: Option<u64>,
    /// Startup recovery behavior for deferred terminal crash windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_policy: Option<RecoveryPolicy>,
    /// Maximum rows one automatic durable cleanup pass may delete before the
    /// pass is skipped. `0` disables the guard.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_max_batch: Option<usize>,
    /// Whether automatic runtime startup runs durable cleanup once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_on_startup: Option<bool>,
    /// WAL size threshold in bytes above which doctor warns. Defaults to 64 MiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wal_warn_bytes: Option<u64>,
    /// Legacy per-profile default model, superseded by `defaults.model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Profile-level display language. Defaults to Chinese when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_locale: Option<DisplayLocale>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            message_reply: Some(MessageReplyMode::Markdown),
            message_reply_migrated: None,
            show_tool_calls: Some(true),
            cot_messages: None,
            reasoning_display: None,
            max_concurrent_runs: Some(10),
            require_mention_in_group: None,
            agent_stop_grace_ms: None,
            run_idle_timeout_minutes: None,
            event_retention_days: None,
            session_retention_days: None,
            outbox_audit_retention_days: None,
            audit_operation_retention_days: None,
            inbound_dedup_retention_days: None,
            recovery_policy: None,
            cleanup_max_batch: None,
            cleanup_on_startup: None,
            wal_warn_bytes: None,
            model: None,
            display_locale: None,
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Access {
    #[serde(default)]
    pub allowed_users: Vec<String>,
    #[serde(default)]
    pub allowed_chats: Vec<String>,
    #[serde(default)]
    pub admins: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_mention_in_group: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_require_mention: Option<BTreeMap<String, bool>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Per-profile agent selection and binary overrides (`agents`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<Vec<AgentKind>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<AgentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binaries: Option<BTreeMap<AgentKind, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub providers: Option<BTreeMap<AgentKind, ProviderConfig>>,
}

/// Per-provider launch overrides (`agents.providers.<id>`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ProviderConfig {
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    pub fn transport(&self) -> Option<crate::domain::runtime::AgentTransport> {
        self.transport
            .as_deref()
            .and_then(crate::domain::runtime::AgentTransport::parse)
    }
}

/// Per-profile defaults for new sessions (`defaults`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub agent_kind: AgentKind,
    #[serde(default)]
    pub mode: ProfileMode,
    #[serde(default)]
    pub accounts: Accounts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferences: Option<Preferences>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<Access>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<AgentsConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defaults: Option<SessionDefaults>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for ProfileConfig {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            agent_kind: AgentKind::Claude,
            mode: ProfileMode::Personal,
            accounts: Accounts::default(),
            preferences: Some(Preferences::default()),
            access: Some(Access::default()),
            secrets: None,
            agents: None,
            defaults: None,
            extra: Map::new(),
        }
    }
}

impl ProfileConfig {
    pub fn new(agent: AgentKind, app_id: &str, secret: SecretInput, tenant: TenantBrand) -> Self {
        Self {
            agent_kind: agent,
            accounts: Accounts {
                app: Some(AppCredentials {
                    id: app_id.to_string(),
                    secret,
                    tenant,
                }),
            },
            ..Self::default()
        }
    }

    pub fn app(&self) -> Option<&AppCredentials> {
        self.accounts.app.as_ref()
    }

    pub fn is_complete(&self) -> bool {
        self.app()
            .map(|app| !app.id.is_empty() && app.secret.is_set())
            .unwrap_or(false)
    }

    /// Message reply mode with the pre-0.1.27 legacy coercion applied
    /// (`text` + not migrated -> `markdown`).
    pub fn message_reply(&self) -> MessageReplyMode {
        let prefs = self.preferences.as_ref();
        if let Some(prefs) = prefs {
            if prefs.message_reply == Some(MessageReplyMode::Text)
                && prefs.message_reply_migrated != Some(true)
            {
                return MessageReplyMode::Markdown;
            }
            if let Some(mode) = prefs.message_reply {
                return mode;
            }
        }
        MessageReplyMode::Markdown
    }

    pub fn show_tool_calls(&self) -> bool {
        self.preferences
            .as_ref()
            .and_then(|p| p.show_tool_calls)
            .unwrap_or(true)
    }

    /// Effective display language for this profile; unset defaults to Chinese.
    pub fn display_locale(&self) -> DisplayLocale {
        self.preferences
            .as_ref()
            .and_then(|p| p.display_locale)
            .unwrap_or_default()
    }

    /// COT process-message mode, defaulting to off (TS `getCotMessages`).
    pub fn cot_messages(&self) -> CotMessagesMode {
        self.preferences
            .as_ref()
            .and_then(|p| p.cot_messages)
            .unwrap_or_default()
    }

    /// Where reasoning is rendered, defaulting to the legacy `auto`
    /// (TS `getReasoningDisplay`).
    pub fn reasoning_display(&self) -> ReasoningDisplay {
        self.preferences
            .as_ref()
            .and_then(|p| p.reasoning_display)
            .unwrap_or_default()
    }

    pub fn max_concurrent_runs(&self) -> u32 {
        self.preferences
            .as_ref()
            .and_then(|p| p.max_concurrent_runs)
            .map(|n| n.clamp(1, 50))
            .unwrap_or(10)
    }

    pub fn agent_stop_grace_ms(&self) -> u64 {
        self.preferences
            .as_ref()
            .and_then(|p| p.agent_stop_grace_ms)
            .map(|n| n.clamp(100, 30_000))
            .unwrap_or(5_000)
    }

    /// Whether a per-provider override has not disabled `agent`.
    fn provider_not_disabled(&self, agent: AgentKind) -> bool {
        self.agents
            .as_ref()
            .and_then(|agents| agents.providers.as_ref())
            .and_then(|providers| providers.get(&agent))
            .is_none_or(ProviderConfig::is_enabled)
    }

    /// Enabled agents for this profile, de-duplicated in configured order.
    /// Missing `agents.enabled` enables the default provider set.
    pub fn enabled_agents(&self) -> Vec<AgentKind> {
        match self
            .agents
            .as_ref()
            .and_then(|agents| agents.enabled.as_ref())
        {
            Some(enabled) => {
                let mut deduped = Vec::new();
                for &agent in enabled {
                    if self.provider_not_disabled(agent) && !deduped.contains(&agent) {
                        deduped.push(agent);
                    }
                }
                deduped
            }
            None => AgentKind::DEFAULT_ENABLED
                .into_iter()
                .filter(|agent| self.provider_not_disabled(*agent))
                .collect(),
        }
    }

    /// Default agent: `defaults.agent` when enabled, then legacy
    /// `agentKind`, then the first enabled agent.
    pub fn default_agent(&self) -> AgentKind {
        let enabled = self.enabled_agents();
        if let Some(agent) = self
            .agents
            .as_ref()
            .and_then(|agents| agents.default)
            .filter(|agent| enabled.contains(agent))
        {
            return agent;
        }
        if let Some(agent) = self.defaults.as_ref().and_then(|defaults| defaults.agent)
            && enabled.contains(&agent)
        {
            return agent;
        }
        if enabled.is_empty() || enabled.contains(&self.agent_kind) {
            return self.agent_kind;
        }
        enabled[0]
    }

    /// Default model: `defaults.model`, falling back to legacy
    /// `preferences.model`.
    pub fn default_model(&self) -> Option<&str> {
        self.defaults
            .as_ref()
            .and_then(|defaults| defaults.model.as_deref())
            .or_else(|| {
                self.preferences
                    .as_ref()
                    .and_then(|preferences| preferences.model.as_deref())
            })
    }

    pub fn default_effort(&self) -> Option<&str> {
        self.defaults
            .as_ref()
            .and_then(|defaults| defaults.effort.as_deref())
    }

    pub fn default_project(&self) -> Option<&str> {
        self.defaults
            .as_ref()
            .and_then(|defaults| defaults.project.as_deref())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RootConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub active_profile: String,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for RootConfig {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            active_profile: String::new(),
            profiles: BTreeMap::new(),
            secrets: None,
            extra: Map::new(),
        }
    }
}

impl RootConfig {
    pub fn profile(&self, name: &str) -> Option<&ProfileConfig> {
        self.profiles.get(name)
    }

    pub fn profile_mut(&mut self, name: &str) -> Option<&mut ProfileConfig> {
        self.profiles.get_mut(name)
    }

    /// The profile named by `activeProfile`, if present.
    ///
    /// Environment overrides are resolved by the persistence layer, which owns
    /// process/environment access; this shared config type stays pure.
    pub fn resolved_profile(&self) -> Option<&str> {
        self.profiles
            .contains_key(&self.active_profile)
            .then_some(self.active_profile.as_str())
    }
}

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_fields_roundtrip() {
        let raw = json!({
            "schemaVersion": 2,
            "activeProfile": "bot",
            "preferences": {},
            "profiles": {
                "bot": {
                    "schemaVersion": 2,
                    "agentKind": "codex",
                    "mode": "personal",
                    "accounts": {
                        "app": {
                            "id": "cli_x",
                            "secret": { "source": "exec", "provider": "bridge", "id": "app-cli_x" },
                            "tenant": "feishu"
                        }
                    },
                    "meeting": { "enabled": true, "futureKnob": 42 },
                    "workspaces": { "default": "/tmp/ws" }
                }
            }
        });

        let root: RootConfig = serde_json::from_value(raw.clone()).unwrap();
        let profile = root.profile("bot").unwrap();
        assert_eq!(profile.agent_kind, AgentKind::Codex);
        assert_eq!(profile.app().unwrap().id, "cli_x");
        assert!(profile.extra.contains_key("meeting"));
        assert!(profile.extra.contains_key("workspaces"));

        let back = serde_json::to_value(&root).unwrap();
        assert_eq!(back["profiles"]["bot"]["meeting"]["futureKnob"], 42);
        assert_eq!(back["profiles"]["bot"]["workspaces"]["default"], "/tmp/ws");
    }

    #[test]
    fn legacy_text_reply_is_coerced() {
        let profile: ProfileConfig = serde_json::from_value(json!({
            "preferences": { "messageReply": "text" }
        }))
        .unwrap();
        assert_eq!(profile.message_reply(), MessageReplyMode::Markdown);

        let migrated: ProfileConfig = serde_json::from_value(json!({
            "preferences": { "messageReply": "text", "messageReplyMigrated": true }
        }))
        .unwrap();
        assert_eq!(migrated.message_reply(), MessageReplyMode::Text);
    }

    #[test]
    fn plain_string_secret_is_accepted() {
        let app: AppCredentials = serde_json::from_value(json!({
            "id": "cli_x", "secret": "plain-secret", "tenant": "lark"
        }))
        .unwrap();
        assert!(matches!(app.secret, SecretInput::Plain(_)));
        assert_eq!(app.tenant, TenantBrand::Lark);
    }

    #[test]
    fn cot_messages_accepts_the_legacy_typescript_values() {
        // TS `getCotMessages` coerces `simple` -> brief and `on` -> detailed.
        for (raw, expected) in [
            ("off", CotMessagesMode::Off),
            ("brief", CotMessagesMode::Brief),
            ("simple", CotMessagesMode::Brief),
            ("detailed", CotMessagesMode::Detailed),
            ("on", CotMessagesMode::Detailed),
        ] {
            let profile: ProfileConfig = serde_json::from_value(json!({
                "preferences": { "cotMessages": raw }
            }))
            .unwrap();
            assert_eq!(profile.cot_messages(), expected, "cotMessages={raw}");
        }

        // A typo still surfaces instead of silently disabling the feature.
        let error = serde_json::from_value::<ProfileConfig>(json!({
            "preferences": { "cotMessages": "loud" }
        }))
        .unwrap_err();
        assert!(
            error.to_string().contains("unknown variant"),
            "unexpected error: {error}"
        );

        // Absent preferences keep the COT feature off (TS default).
        let empty: ProfileConfig = serde_json::from_value(json!({})).unwrap();
        assert_eq!(empty.cot_messages(), CotMessagesMode::Off);
        assert!(!empty.cot_messages().is_enabled());
        assert_eq!(empty.reasoning_display(), ReasoningDisplay::Auto);
    }

    #[test]
    fn reasoning_display_resolves_every_typed_value_and_defaults_to_auto() {
        for (raw, expected) in [
            ("auto", ReasoningDisplay::Auto),
            ("off", ReasoningDisplay::Off),
            ("inline", ReasoningDisplay::Inline),
            ("bubble", ReasoningDisplay::Bubble),
        ] {
            let profile: ProfileConfig = serde_json::from_value(json!({
                "preferences": { "reasoningDisplay": raw }
            }))
            .unwrap();
            assert_eq!(profile.reasoning_display(), expected, "display={raw}");
        }
        let missing: ProfileConfig = serde_json::from_value(json!({ "preferences": {} })).unwrap();
        assert_eq!(missing.reasoning_display(), ReasoningDisplay::Auto);
    }

    #[test]
    fn opencode_agent_kind_serde_and_metadata() {
        let encoded = serde_json::to_value(AgentKind::Opencode).unwrap();
        assert_eq!(encoded, json!("opencode"));

        let decoded: AgentKind = serde_json::from_value(json!("opencode")).unwrap();
        assert_eq!(decoded, AgentKind::Opencode);
        assert_eq!(decoded.binary_name(), "opencode");
        assert_eq!(decoded.display_name(), "OpenCode");
        assert_eq!(
            AgentKind::DEFAULT_ENABLED,
            [
                AgentKind::Claude,
                AgentKind::Codex,
                AgentKind::Opencode,
                AgentKind::Pi,
                AgentKind::Omp
            ]
        );
        assert!(AgentKind::ALL.contains(&AgentKind::Omp));
    }

    #[test]
    fn agents_and_defaults_parse_and_default_when_missing() {
        let profile: ProfileConfig = serde_json::from_value(json!({
            "agents": {
                "enabled": ["opencode", "claude"],
                "binaries": { "opencode": "/opt/opencode" }
            },
            "defaults": {
                "agent": "opencode",
                "project": "/tmp/ws",
                "model": "model-x",
                "effort": "high"
            }
        }))
        .unwrap();
        let agents = profile.agents.as_ref().unwrap();
        assert_eq!(
            agents.enabled,
            Some(vec![AgentKind::Opencode, AgentKind::Claude])
        );
        assert_eq!(
            agents.binaries.as_ref().unwrap().get(&AgentKind::Opencode),
            Some(&"/opt/opencode".to_string())
        );
        let defaults = profile.defaults.as_ref().unwrap();
        assert_eq!(defaults.agent, Some(AgentKind::Opencode));
        assert_eq!(defaults.project.as_deref(), Some("/tmp/ws"));
        assert_eq!(defaults.model.as_deref(), Some("model-x"));
        assert_eq!(defaults.effort.as_deref(), Some("high"));

        let back = serde_json::to_value(&profile).unwrap();
        assert_eq!(back["agents"]["enabled"], json!(["opencode", "claude"]));
        assert_eq!(
            back["agents"]["binaries"]["opencode"],
            json!("/opt/opencode")
        );
        assert_eq!(back["defaults"]["agent"], json!("opencode"));

        let empty: ProfileConfig = serde_json::from_value(json!({})).unwrap();
        assert!(empty.agents.is_none());
        assert!(empty.defaults.is_none());
        assert_eq!(empty.enabled_agents(), AgentKind::DEFAULT_ENABLED.to_vec());
        assert_eq!(empty.default_agent(), AgentKind::Claude);
        assert_eq!(empty.default_model(), None);
        assert_eq!(empty.default_effort(), None);
        assert_eq!(empty.default_project(), None);

        // Legacy JSON round-trips without injecting the new optional keys.
        let legacy = json!({
            "agentKind": "codex",
            "preferences": { "model": "legacy-model", "futureKnob": true }
        });
        let legacy_profile: ProfileConfig = serde_json::from_value(legacy).unwrap();
        assert_eq!(legacy_profile.agent_kind, AgentKind::Codex);
        let legacy_back = serde_json::to_value(&legacy_profile).unwrap();
        assert!(legacy_back.get("agents").is_none());
        assert!(legacy_back.get("defaults").is_none());
        assert_eq!(legacy_back["preferences"]["futureKnob"], json!(true));
        assert_eq!(legacy_profile.default_model(), Some("legacy-model"));
    }

    #[test]
    fn enabled_agents_defaults_to_all_and_dedupes() {
        let default_profile: ProfileConfig = serde_json::from_value(json!({})).unwrap();
        assert_eq!(
            default_profile.enabled_agents(),
            AgentKind::DEFAULT_ENABLED.to_vec()
        );

        let profile: ProfileConfig = serde_json::from_value(json!({
            "agents": { "enabled": ["opencode", "claude", "opencode", "codex", "claude"] }
        }))
        .unwrap();
        assert_eq!(
            profile.enabled_agents(),
            vec![AgentKind::Opencode, AgentKind::Claude, AgentKind::Codex]
        );

        let none_enabled: ProfileConfig = serde_json::from_value(json!({
            "agents": { "enabled": [] }
        }))
        .unwrap();
        assert!(none_enabled.enabled_agents().is_empty());
    }

    #[test]
    fn default_agent_follows_priority() {
        let defaults_enabled: ProfileConfig = serde_json::from_value(json!({
            "agentKind": "codex",
            "agents": { "enabled": ["claude", "opencode"] },
            "defaults": { "agent": "opencode" }
        }))
        .unwrap();
        assert_eq!(defaults_enabled.default_agent(), AgentKind::Opencode);

        let defaults_not_enabled: ProfileConfig = serde_json::from_value(json!({
            "agentKind": "codex",
            "agents": { "enabled": ["claude", "codex"] },
            "defaults": { "agent": "opencode" }
        }))
        .unwrap();
        assert_eq!(defaults_not_enabled.default_agent(), AgentKind::Codex);

        let legacy_not_enabled: ProfileConfig = serde_json::from_value(json!({
            "agentKind": "codex",
            "agents": { "enabled": ["claude", "opencode"] }
        }))
        .unwrap();
        assert_eq!(legacy_not_enabled.default_agent(), AgentKind::Claude);

        let implicit_legacy: ProfileConfig = serde_json::from_value(json!({
            "agents": { "enabled": ["opencode"] }
        }))
        .unwrap();
        assert_eq!(implicit_legacy.default_agent(), AgentKind::Opencode);

        let legacy: ProfileConfig =
            serde_json::from_value(json!({ "agentKind": "codex" })).unwrap();
        assert_eq!(legacy.default_agent(), AgentKind::Codex);
    }

    #[test]
    fn default_model_and_session_defaults_fallbacks() {
        let profile: ProfileConfig = serde_json::from_value(json!({
            "preferences": { "model": "legacy-model" },
            "defaults": {
                "model": "new-model",
                "effort": "medium",
                "project": "/tmp/project"
            }
        }))
        .unwrap();
        assert_eq!(profile.default_model(), Some("new-model"));
        assert_eq!(profile.default_effort(), Some("medium"));
        assert_eq!(profile.default_project(), Some("/tmp/project"));

        let legacy: ProfileConfig = serde_json::from_value(json!({
            "preferences": { "model": "legacy-model" }
        }))
        .unwrap();
        assert_eq!(legacy.default_model(), Some("legacy-model"));
        assert_eq!(legacy.default_effort(), None);
        assert_eq!(legacy.default_project(), None);
    }
}
