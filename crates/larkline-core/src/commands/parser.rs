//! Platform-agnostic command classification and parser rules.

use crate::config::{AgentKind, MessageReplyMode, ProfileConfig, SecretInput, TenantBrand};
use larkline_kernel::domain::runtime::AgentTransport;

/// `/session` usage text.
pub const SESSION_USAGE: &str = "用法：`/session [show|project <名称|路径>|agent <claude|codex|opencode|pi|omp>|model <模型|default>|effort <思考强度|default>]`";

/// `/agent` usage text.
pub const AGENT_USAGE: &str = "用法：`/agent [list|show|use <provider>|capabilities]`\n\
可用 Provider：claude、codex、opencode、pi、omp";

/// Commands dispatched by the built-in command module.
pub fn is_owned_command(command: &str) -> bool {
    matches!(
        command,
        "/account"
            | "/agent"
            | "/cd"
            | "/clear"
            | "/doc"
            | "/doctor"
            | "/exit"
            | "/invite"
            | "/new"
            | "/ps"
            | "/reconnect"
            | "/remove"
            | "/reset"
            | "/resume"
            | "/session"
            | "/timeout"
            | "/ws"
            | "/task"
            | "/diff"
            | "/test"
            | "/build"
            | "/lint"
            | "/project"
            | "/pr"
            | "/ci"
            | "/lang"
            | "/model"
            | "/effort"
            | "/context"
            | "/usage"
            | "/compact"
            | "/review"
            | "/init"
            | "/permissions"
            | "/mcp"
            | "/skills"
            | "/memory"
            | "/export"
            | "/plan"
            | "/fork"
            | "/undo"
            | "/agents"
    )
}

/// Whether the dispatcher gates `command` as an admin command.
pub fn is_admin_command(command: &str) -> bool {
    matches!(
        command,
        "/account"
            | "/cd"
            | "/doctor"
            | "/exit"
            | "/invite"
            | "/ps"
            | "/reconnect"
            | "/remove"
            | "/ws"
    )
}

/// Canonical spelling for command aliases (`/work` -> `/ws`).
pub fn canonical_command(command: &str) -> &str {
    match command {
        "/work" => "/ws",
        "/language" => "/lang",
        "/models" => "/model",
        other => other,
    }
}

/// Rewrite the legacy `/new chat ...` alias to `/new ...` argument text.
pub fn new_chat_alias_args(args: &str) -> Option<&str> {
    let trimmed = args.trim_start();
    let rest = trimmed.strip_prefix("chat")?;
    if rest.is_empty() {
        Some("")
    } else if rest.starts_with(char::is_whitespace) {
        Some(rest.trim_start())
    } else {
        None
    }
}

/// Parsed `/agent` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentCommand {
    List,
    Show,
    Use(String),
    Capabilities,
    Usage,
}

/// Pure `/agent` parser. Bare `/agent` behaves like `/agent list`.
pub fn parse_agent(args: &str) -> AgentCommand {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return AgentCommand::List;
    }
    let (sub, rest) = match trimmed.find(char::is_whitespace) {
        Some(index) => (&trimmed[..index], trimmed[index..].trim()),
        None => (trimmed, ""),
    };
    match (sub.to_ascii_lowercase().as_str(), rest.is_empty()) {
        ("list", true) => AgentCommand::List,
        ("show", true) => AgentCommand::Show,
        ("use", false) => AgentCommand::Use(rest.to_string()),
        ("capabilities" | "caps", true) => AgentCommand::Capabilities,
        _ => AgentCommand::Usage,
    }
}

/// Parsed `/session` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCommand {
    Show,
    Project(String),
    Agent(String),
    Model(String),
    Effort(String),
    Usage,
}

/// Pure `/session` parser.
pub fn parse_session(args: &str) -> SessionCommand {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return SessionCommand::Show;
    }
    let (sub, rest) = match trimmed.find(char::is_whitespace) {
        Some(index) => (&trimmed[..index], trimmed[index..].trim()),
        None => (trimmed, ""),
    };
    match (sub, rest.is_empty()) {
        ("show", true) => SessionCommand::Show,
        ("show", false) => SessionCommand::Usage,
        ("project", false) => SessionCommand::Project(rest.to_string()),
        ("agent", false) => SessionCommand::Agent(rest.to_string()),
        ("model", false) => SessionCommand::Model(rest.to_string()),
        ("effort", false) => SessionCommand::Effort(rest.to_string()),
        _ => SessionCommand::Usage,
    }
}

/// Whether a handled command should keep the scope's pending queue.
pub fn preserves_pending(command: &str, args: &str) -> bool {
    match command {
        "/session" => matches!(
            parse_session(args),
            SessionCommand::Show
                | SessionCommand::Model(_)
                | SessionCommand::Effort(_)
                | SessionCommand::Usage
        ),
        "/agent" => !matches!(parse_agent(args), AgentCommand::Use(_)),
        "/diff" | "/project" | "/pr" | "/ci" => true,
        "/task" => {
            let trimmed = args.trim();
            trimmed.is_empty()
                || trimmed == "list"
                || trimmed.starts_with("show ")
                || trimmed.starts_with("cancel ")
                || trimmed.starts_with("retry ")
        }
        // `/resume` intentionally interrupts the live run via
        // `interrupt_scope` without dropping queued messages; queued work
        // should continue in the resumed session.
        "/resume" => true,
        "/test" | "/build" | "/lint" => true,
        "/lang" | "/language" => true,
        "/model" | "/models" | "/effort" | "/context" | "/usage" => true,
        "/permissions" | "/mcp" | "/skills" | "/memory" | "/export" | "/agents" => true,
        "/compact" => true,
        "/plan" if args.trim().is_empty() || args.trim().eq_ignore_ascii_case("show") => true,
        _ => false,
    }
}

/// Parse a stable provider id/alias accepted by `/agent`, `/session agent`
/// and `/new --agent`.
pub fn parse_provider_id(raw: &str) -> Option<AgentKind> {
    let normalized = raw.trim().to_ascii_lowercase();
    if matches!(
        normalized.as_str(),
        "claude-code" | "claude code" | "claude_code"
    ) {
        return Some(AgentKind::Claude);
    }
    AgentKind::from_provider_id(&normalized)
}

/// Parse an agent id/name accepted by `/session agent`.
pub fn parse_session_agent(raw: &str) -> Option<AgentKind> {
    parse_provider_id(raw)
}

/// Effective transport for `kind`: explicit `agents.providers.<id>.transport`
/// when present and valid, otherwise the provider default (Pi defaults to ACP,
/// OMP and the legacy Claude/Codex providers stay native).
pub fn agent_transport(profile: &ProfileConfig, kind: AgentKind) -> AgentTransport {
    profile
        .agents
        .as_ref()
        .and_then(|agents| agents.providers.as_ref())
        .and_then(|providers| providers.get(&kind))
        .and_then(|provider| provider.transport())
        .unwrap_or_else(|| kind.default_transport())
}

/// Whether the transport came from an explicit `agents.providers` entry.
pub fn agent_transport_is_configured(profile: &ProfileConfig, kind: AgentKind) -> bool {
    profile
        .agents
        .as_ref()
        .and_then(|agents| agents.providers.as_ref())
        .and_then(|providers| providers.get(&kind))
        .and_then(|provider| provider.transport())
        .is_some()
}

/// One access-list target extracted from a message mention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandTarget {
    pub open_id: String,
    pub name: Option<String>,
}

impl CommandTarget {
    pub fn label(&self) -> String {
        self.name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| self.open_id.clone())
    }
}

/// Access-list kind addressed by `/invite` and `/remove`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessKind {
    User,
    Admin,
    Group,
}

impl AccessKind {
    pub fn label(self) -> &'static str {
        match self {
            AccessKind::User => "用户白名单",
            AccessKind::Admin => "管理员",
            AccessKind::Group => "响应群名单",
        }
    }
}

/// Parsed `/invite` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InviteCommand {
    /// `/invite all group`
    AllGroups,
    /// `/invite group`
    Group,
    /// `/invite user|admin @…`
    Targets {
        kind: AccessKind,
        targets: Vec<CommandTarget>,
    },
    /// Missing or unknown kind.
    Usage,
}

/// Parsed `/remove` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoveCommand {
    Group,
    Targets {
        kind: AccessKind,
        targets: Vec<CommandTarget>,
    },
    Usage,
}

pub fn lower_tokens(args: &str) -> Vec<String> {
    args.split_whitespace()
        .map(|token| token.to_ascii_lowercase())
        .collect()
}

pub fn kind_from_tokens(tokens: &[String]) -> Option<AccessKind> {
    tokens.iter().find_map(|token| match token.as_str() {
        "user" => Some(AccessKind::User),
        "admin" => Some(AccessKind::Admin),
        "group" => Some(AccessKind::Group),
        _ => None,
    })
}

/// Pure `/invite` parser. Mentions are resolved by the caller because only a
/// [`NormalizedMessage`] knows them.
pub fn parse_invite(args: &str, targets: Vec<CommandTarget>) -> InviteCommand {
    let tokens = lower_tokens(args);
    if tokens.iter().any(|token| token == "all") && tokens.iter().any(|token| token == "group") {
        return InviteCommand::AllGroups;
    }
    match kind_from_tokens(&tokens) {
        None => InviteCommand::Usage,
        Some(AccessKind::Group) => InviteCommand::Group,
        Some(kind) => InviteCommand::Targets { kind, targets },
    }
}

/// Pure `/remove` parser.
pub fn parse_remove(args: &str, targets: Vec<CommandTarget>) -> RemoveCommand {
    let tokens = lower_tokens(args);
    match kind_from_tokens(&tokens) {
        None => RemoveCommand::Usage,
        Some(AccessKind::Group) => RemoveCommand::Group,
        Some(kind) => RemoveCommand::Targets { kind, targets },
    }
}

/// Validate a target id before it enters a persisted access list.
pub fn normalize_target_id(raw: &str) -> Option<String> {
    let id = raw.trim();
    if id.is_empty()
        || id.chars().count() > 128
        || id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    Some(id.to_string())
}

pub fn access_targets_reply(label: &str, added: &[String], already: &[String]) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !added.is_empty() {
        parts.push(format!("✅ 已把 {} 加入{label}。", added.join("、")));
    }
    if !already.is_empty() {
        parts.push(format!("_{} 已经在{label}里，跳过。_", already.join("、")));
    }
    if parts.is_empty() {
        "未做任何修改。".to_string()
    } else {
        parts.join("\n")
    }
}

pub fn access_remove_reply(label: &str, removed: &[String], not_there: &[String]) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !removed.is_empty() {
        parts.push(format!("✅ 已把 {} 移出{label}。", removed.join("、")));
    }
    if !not_there.is_empty() {
        parts.push(format!(
            "{} 本来就不在{label}里，无需移除。",
            not_there.join("、")
        ));
    }
    if parts.is_empty() {
        "未做任何修改。".to_string()
    } else {
        parts.join("\n")
    }
}

pub fn kind_name(kind: AccessKind) -> &'static str {
    match kind {
        AccessKind::User => "user",
        AccessKind::Admin => "admin",
        AccessKind::Group => "group",
    }
}

pub fn dedupe(list: &[String]) -> Vec<String> {
    let mut unique: Vec<String> = Vec::with_capacity(list.len());
    for id in list {
        if !unique.iter().any(|existing| existing == id) {
            unique.push(id.clone());
        }
    }
    unique
}

/// Parsed `/resume` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeCommand {
    /// List recent sessions. The port cannot list history, but the limit is
    /// still parsed so `/resume 3` behaves like the TS list form.
    List { limit: usize },
    /// List one page of the local catalog.
    Page { limit: usize, page: usize },
    /// Search the merged session catalog by id, title, source, scope or cwd.
    Search { query: String },
    /// Apply a known session id.
    Use { session_id: String },
}

/// Pure `/resume` parser.
///
/// TS only applies a session for `/resume use <nonce>`; the Rust port also
/// accepts `/resume <session-id>` because that is the documented recovery path
/// here. Numeric arguments keep the TS list semantics (1-20, else 5).
pub fn parse_resume(args: &str) -> ResumeCommand {
    let mut parts = args.split_whitespace();
    let sub = parts.next().unwrap_or_default();
    let rest = parts.collect::<Vec<_>>().join(" ");
    if sub == "page" {
        let page = rest
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|page| *page > 0)
            .unwrap_or(1);
        return ResumeCommand::Page { limit: 5, page };
    }
    if sub == "search" {
        let query = rest.trim();
        if query.is_empty() {
            return ResumeCommand::List { limit: 5 };
        }
        return ResumeCommand::Search {
            query: query.to_string(),
        };
    }
    if sub == "use" {
        if !rest.trim().is_empty() {
            return ResumeCommand::Use {
                session_id: rest.trim().to_string(),
            };
        }
        return ResumeCommand::List { limit: 5 };
    }
    match sub.parse::<u32>() {
        Ok(n) if (1..=20).contains(&n) => ResumeCommand::List { limit: n as usize },
        Ok(_) => ResumeCommand::List { limit: 5 },
        Err(_) if !sub.is_empty() => ResumeCommand::Use {
            session_id: sub.to_string(),
        },
        Err(_) => ResumeCommand::List { limit: 5 },
    }
}

/// Parsed `/timeout` request, including the scope it targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeoutRequest {
    pub scope: String,
    /// Empty means "show the effective value"; otherwise `off`, `default` or
    /// a minute count.
    pub value: String,
    /// True when the request named an explicit `comment:<hash>` scope.
    pub targeted: bool,
}

/// Pure `/timeout` parser, a direct port of `parseTimeoutTarget`.
pub fn parse_timeout(args: &str, current_scope: &str) -> TimeoutRequest {
    let input = args.trim().to_ascii_lowercase();
    let parts: Vec<&str> = input.split_whitespace().collect();
    let first = parts.first().copied().unwrap_or_default();
    if first.starts_with("comment:") {
        return TimeoutRequest {
            scope: first.to_string(),
            value: parts[1..].join(" "),
            targeted: true,
        };
    }
    TimeoutRequest {
        scope: current_scope.to_string(),
        value: input,
        targeted: false,
    }
}

pub fn global_idle_timeout_minutes(profile: &ProfileConfig) -> u64 {
    profile
        .preferences
        .as_ref()
        .and_then(|preferences| preferences.run_idle_timeout_minutes)
        .filter(|minutes| *minutes > 0)
        .map(|minutes| minutes.clamp(1, 120))
        .unwrap_or(0)
}

/// Parsed `/ws` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsCommand {
    List,
    Save(String),
    Use(String),
    Remove(String),
    Usage,
}

/// Pure `/ws` parser, port of `handleWs`.
pub fn parse_ws(args: &str) -> WsCommand {
    let mut parts = args.split_whitespace();
    let sub = parts.next().unwrap_or_default();
    let name = parts.collect::<Vec<_>>().join(" ");
    match sub {
        "" | "list" => WsCommand::List,
        "save" => WsCommand::Save(name),
        "use" => WsCommand::Use(name),
        "remove" | "rm" => WsCommand::Remove(name),
        _ => WsCommand::Usage,
    }
}

/// Pure `/exit` parser: the target, or `None` for the usage reply.
pub fn parse_exit_target(args: &str) -> Option<String> {
    let target = args.trim();
    (!target.is_empty()).then(|| target.to_string())
}

pub fn secret_status(profile: &ProfileConfig) -> &'static str {
    let Some(app) = profile.app() else {
        return "app secret: missing";
    };
    if !app.secret.is_set() {
        return "app secret: missing";
    }
    match &app.secret {
        SecretInput::Plain(_) => "app secret: configured (plaintext)",
        SecretInput::Reference(_) => "app secret: configured (keystore reference)",
    }
}

pub fn agent_kind_label(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Opencode => "opencode",
        AgentKind::Pi => "pi",
        AgentKind::Omp => "omp",
    }
}

pub fn tenant_label(tenant: TenantBrand) -> &'static str {
    match tenant {
        TenantBrand::Feishu => "feishu",
        TenantBrand::Lark => "lark",
    }
}

pub fn normalize_session_id(raw: &str) -> Result<String, String> {
    let id = raw.trim();
    if id.is_empty() {
        return Err("用法：`/resume use <session-id>`".to_string());
    }
    if id.chars().count() > 256
        || id.starts_with('-')
        || id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(format!("无效的 session id：`{id}`"));
    }
    Ok(id.to_string())
}

/// Parsed `/account` form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountCommand {
    Show,
    Change,
    Usage,
}

/// Pure `/account` parser. The TS handler is case-sensitive.
pub fn parse_account(args: &str) -> AccountCommand {
    match args.split_whitespace().next().unwrap_or_default() {
        "" => AccountCommand::Show,
        // `submit`/`cancel` only exist for the CardKit form, which this build
        // does not render; treat them as "change" so the caller sees honest
        // onboarding guidance rather than silence.
        "change" | "submit" | "cancel" => AccountCommand::Change,
        _ => AccountCommand::Usage,
    }
}

/// `/config` usage text (also returned for unknown keys/values).
pub const CONFIG_USAGE: &str = "用法：\n\
     /config 查看当前配置\n\
     /config set messageReply <card|markdown|text>\n\
     /config set showToolCalls <true|false>\n\
     /config set maxConcurrentRuns <1-50>\n\
     /config set displayLocale <zh|en>\n\
     （修改需管理员）";

/// One preference that `/config set` may persist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferenceEdit {
    MessageReply(MessageReplyMode),
    ShowToolCalls(bool),
    MaxConcurrentRuns(u32),
    DisplayLocale(larkline_i18n::DisplayLocale),
}

/// Validate a `/config set <key> <value>` pair.
///
/// Only the writable subset is accepted; everything else returns the usage
/// text or a value-specific error so a typo never silently no-ops.
pub fn parse_config_set(key: &str, value: &str) -> Result<PreferenceEdit, String> {
    let value = value.trim();
    match key {
        "messageReply" => {
            let mode = match value.to_ascii_lowercase().as_str() {
                "card" => MessageReplyMode::Card,
                "markdown" => MessageReplyMode::Markdown,
                "text" => MessageReplyMode::Text,
                _ => {
                    return Err(format!(
                        "messageReply 只接受 card|markdown|text，收到 `{value}`。\n\n{CONFIG_USAGE}"
                    ));
                }
            };
            Ok(PreferenceEdit::MessageReply(mode))
        }
        "showToolCalls" => match value.to_ascii_lowercase().as_str() {
            "true" => Ok(PreferenceEdit::ShowToolCalls(true)),
            "false" => Ok(PreferenceEdit::ShowToolCalls(false)),
            _ => Err(format!(
                "showToolCalls 只接受 true|false，收到 `{value}`。\n\n{CONFIG_USAGE}"
            )),
        },
        "displayLocale" => {
            let locale = larkline_i18n::DisplayLocale::parse(value).ok_or_else(|| {
                format!("displayLocale 只接受 zh|en，收到 `{value}`。\n\n{CONFIG_USAGE}")
            })?;
            Ok(PreferenceEdit::DisplayLocale(locale))
        }
        "maxConcurrentRuns" => {
            // Match the TypeScript config card: numbers are floored and
            // clamped to 1..=50. A non-number is a typo, not a clamp target.
            let parsed = value.parse::<f64>().map_err(|_| {
                format!("maxConcurrentRuns 只接受 1-50 的整数，收到 `{value}`。\n\n{CONFIG_USAGE}")
            })?;
            if !parsed.is_finite() || parsed < 1.0 {
                return Err(format!(
                    "maxConcurrentRuns 只接受 1-50 的整数，收到 `{value}`。\n\n{CONFIG_USAGE}"
                ));
            }
            Ok(PreferenceEdit::MaxConcurrentRuns(
                (parsed.floor() as u64).clamp(1, 50) as u32,
            ))
        }
        "" => Err(CONFIG_USAGE.to_string()),
        other => Err(format!("未知配置项 `{other}`。\n\n{CONFIG_USAGE}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AgentsConfig, ProviderConfig};

    #[test]
    fn parses_agent_subcommands_and_rejects_bad_shapes() {
        assert_eq!(parse_agent(""), AgentCommand::List);
        assert_eq!(parse_agent("list"), AgentCommand::List);
        assert_eq!(parse_agent("LIST"), AgentCommand::List);
        assert_eq!(parse_agent("show"), AgentCommand::Show);
        assert_eq!(
            parse_agent("use codex"),
            AgentCommand::Use("codex".to_string())
        );
        assert_eq!(parse_agent("USE pi"), AgentCommand::Use("pi".to_string()));
        assert_eq!(parse_agent("capabilities"), AgentCommand::Capabilities);
        assert_eq!(parse_agent("caps"), AgentCommand::Capabilities);
        assert_eq!(parse_agent("use"), AgentCommand::Usage);
        assert_eq!(parse_agent("list extra"), AgentCommand::Usage);
        assert_eq!(parse_agent("show codex"), AgentCommand::Usage);
        assert_eq!(parse_agent("capabilities extra"), AgentCommand::Usage);
        assert_eq!(parse_agent("nope"), AgentCommand::Usage);
    }

    #[test]
    fn provider_ids_cover_every_stable_provider() {
        for (raw, expected) in [
            ("claude", AgentKind::Claude),
            ("claude-code", AgentKind::Claude),
            ("claude code", AgentKind::Claude),
            ("codex", AgentKind::Codex),
            ("CODEX", AgentKind::Codex),
            ("opencode", AgentKind::Opencode),
            ("open-code", AgentKind::Opencode),
            ("pi", AgentKind::Pi),
            ("pi-coding-agent", AgentKind::Pi),
            ("omp", AgentKind::Omp),
            ("oh-my-pi", AgentKind::Omp),
        ] {
            assert_eq!(parse_provider_id(raw), Some(expected), "raw={raw}");
            assert_eq!(parse_session_agent(raw), Some(expected), "raw={raw}");
        }
        assert_eq!(parse_provider_id("bogus"), None);
        assert_eq!(parse_provider_id(""), None);
    }

    #[test]
    fn agent_transport_defaults_and_profile_overrides() {
        let profile = ProfileConfig::default();
        assert_eq!(
            agent_transport(&profile, AgentKind::Claude),
            AgentTransport::NativeStdio
        );
        assert_eq!(
            agent_transport(&profile, AgentKind::Codex),
            AgentTransport::NativeStdio
        );
        assert_eq!(
            agent_transport(&profile, AgentKind::Opencode),
            AgentTransport::AcpStdio
        );
        assert_eq!(
            agent_transport(&profile, AgentKind::Pi),
            AgentTransport::NativeJsonRpc
        );
        assert_eq!(
            agent_transport(&profile, AgentKind::Omp),
            AgentTransport::AcpStdio
        );
        assert!(!agent_transport_is_configured(&profile, AgentKind::Claude));

        let configured = ProfileConfig {
            agents: Some(AgentsConfig {
                providers: Some(std::collections::BTreeMap::from([
                    (
                        AgentKind::Claude,
                        ProviderConfig {
                            transport: Some("acp".to_string()),
                            ..ProviderConfig::default()
                        },
                    ),
                    (
                        AgentKind::Pi,
                        ProviderConfig {
                            transport: Some("native".to_string()),
                            mode: Some("rpc".to_string()),
                            args: Some(vec!["--serve".to_string()]),
                            ..ProviderConfig::default()
                        },
                    ),
                ])),
                ..AgentsConfig::default()
            }),
            ..ProfileConfig::default()
        };
        assert_eq!(
            agent_transport(&configured, AgentKind::Claude),
            AgentTransport::AcpStdio
        );
        assert_eq!(
            agent_transport(&configured, AgentKind::Pi),
            AgentTransport::NativeStdio
        );
        assert!(agent_transport_is_configured(
            &configured,
            AgentKind::Claude
        ));
        // Invalid explicit values fall back to the provider default.
        let invalid = ProfileConfig {
            agents: Some(AgentsConfig {
                providers: Some(std::collections::BTreeMap::from([(
                    AgentKind::Pi,
                    ProviderConfig {
                        transport: Some("bogus".to_string()),
                        ..ProviderConfig::default()
                    },
                )])),
                ..AgentsConfig::default()
            }),
            ..ProfileConfig::default()
        };
        assert_eq!(
            agent_transport(&invalid, AgentKind::Pi),
            AgentTransport::NativeJsonRpc
        );
        assert!(!agent_transport_is_configured(&invalid, AgentKind::Pi));
    }

    #[test]
    fn agent_preserves_pending_only_for_read_only_subcommands() {
        assert!(preserves_pending("/agent", ""));
        assert!(preserves_pending("/agent", "list"));
        assert!(preserves_pending("/agent", "show"));
        assert!(preserves_pending("/agent", "capabilities"));
        assert!(!preserves_pending("/agent", "use codex"));
        assert!(preserves_pending("/agent", "bogus"));
        assert!(is_owned_command("/agent"));
        assert!(!is_admin_command("/agent"));
    }

    #[test]
    fn display_locale_is_a_valid_config_preference() {
        assert_eq!(
            parse_config_set("displayLocale", "en").unwrap(),
            PreferenceEdit::DisplayLocale(larkline_i18n::DisplayLocale::En)
        );
        assert_eq!(
            parse_config_set("displayLocale", "中文").unwrap(),
            PreferenceEdit::DisplayLocale(larkline_i18n::DisplayLocale::Zh)
        );
        assert!(parse_config_set("displayLocale", "fr").is_err());
        assert!(CONFIG_USAGE.contains("displayLocale <zh|en>"));
    }
}
