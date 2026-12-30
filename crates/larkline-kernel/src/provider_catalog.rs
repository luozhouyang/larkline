//! Built-in provider definitions and the profile-merged provider catalog.
//!
//! The catalog is the single source of truth for provider metadata: stable
//! ids/aliases, display names, default binaries/arguments, environment
//! allowlists, transports, capability baselines, probe settings, history
//! sources and instructions-file conventions. It stays pure (no process or
//! filesystem access) so kernel/contract/core layers can depend on it.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use larkline_i18n::Localizer;

use crate::config::{CapabilityOverrides, ProfileConfig, ProviderConfig};
use crate::domain::capabilities::{
    AgentCapabilities, CapabilitySupport, CommandCapabilities, CommandSupport, efforts_for_table,
    models_for_table,
};
use crate::domain::{AgentTransport, ProviderId};

/// Where a provider definition comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderOrigin {
    Builtin,
    Custom,
}

/// Static model/effort table used by a capability baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionTable {
    DefaultOnly,
    Claude,
    Codex,
}

/// How explicit model/effort values are validated before negotiation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionValidation {
    /// Validate against the static option table.
    Static,
    /// Defer validation until a negotiated capability snapshot exists.
    Dynamic,
}

/// Static capability template mirrored by [`AgentCapabilities`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilityTemplate {
    pub streaming: bool,
    pub thinking: CapabilitySupport,
    pub tool_updates: bool,
    pub permission_requests: bool,
    pub user_questions: bool,
    pub image_input: bool,
    pub file_attachments: bool,
    pub session_resume: bool,
    pub model_selection: bool,
    pub effort_selection: bool,
    pub mode_selection: bool,
    pub plan_updates: bool,
    pub diff_updates: bool,
    pub usage: bool,
    pub subagents: bool,
}

impl CapabilityTemplate {
    /// Template used by the existing native providers (and legacy ACP OMP).
    pub const FULL: Self = Self {
        streaming: true,
        thinking: CapabilitySupport::Supported,
        tool_updates: true,
        permission_requests: true,
        user_questions: true,
        image_input: true,
        file_attachments: true,
        session_resume: true,
        model_selection: true,
        effort_selection: true,
        mode_selection: true,
        plan_updates: true,
        diff_updates: true,
        usage: true,
        subagents: false,
    };

    /// OpenCode's conservative pre-negotiation template.
    pub const OPENCODE: Self = Self {
        streaming: true,
        thinking: CapabilitySupport::Unknown,
        tool_updates: true,
        permission_requests: true,
        user_questions: false,
        image_input: false,
        file_attachments: true,
        session_resume: true,
        model_selection: true,
        effort_selection: true,
        mode_selection: false,
        plan_updates: true,
        diff_updates: true,
        usage: true,
        subagents: false,
    };

    /// Conservative template for ACP providers before `initialize` returns.
    pub const ACP_CONSERVATIVE: Self = Self {
        streaming: true,
        thinking: CapabilitySupport::Unknown,
        tool_updates: true,
        permission_requests: true,
        user_questions: false,
        image_input: false,
        file_attachments: false,
        session_resume: false,
        model_selection: false,
        effort_selection: false,
        mode_selection: false,
        plan_updates: false,
        diff_updates: false,
        usage: false,
        subagents: false,
    };
}

/// Static capability baseline for one provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityBaseline {
    pub models: OptionTable,
    pub efforts: OptionTable,
    pub template: CapabilityTemplate,
    pub validation: OptionValidation,
    /// Whether a driver replaces/adjusts these values from a protocol handshake.
    pub negotiated: bool,
    pub overrides: CapabilityOverrides,
    /// Static command support baseline; ACP may refine it at session setup.
    pub commands: CommandCapabilities,
}

impl CapabilityBaseline {
    /// Conservative ACP baseline: negotiated fields are only trusted after the
    /// handshake; explicit overrides may raise them.
    pub fn acp() -> Self {
        Self {
            models: OptionTable::DefaultOnly,
            efforts: OptionTable::DefaultOnly,
            template: CapabilityTemplate::ACP_CONSERVATIVE,
            validation: OptionValidation::Dynamic,
            negotiated: true,
            overrides: CapabilityOverrides::default(),
            commands: CommandCapabilities::acp_defaults(),
        }
    }
}

/// Where session history for a provider is discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistorySource {
    ClaudeJsonl,
    CodexJsonl,
    PiJsonl,
    OmpJsonl,
    OpencodeCli,
    AcpSessionList,
    None,
}

/// Bridge-native session operations supported by a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOpsSupport {
    None,
    PiNative,
}

/// A file/directory location inspected for one provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectorPath {
    /// Relative to the active project cwd.
    Project(String),
    /// Relative to the current user's home directory.
    Home(String),
}

impl InspectorPath {
    pub fn resolve(
        &self,
        cwd: &std::path::Path,
        home: Option<&std::path::Path>,
    ) -> Option<std::path::PathBuf> {
        match self {
            Self::Project(rel) => Some(cwd.join(rel)),
            Self::Home(rel) => home.map(|home| home.join(rel)),
        }
    }
}

/// Files/directories inspected by `/mcp`, `/memory`, `/skills` and `/agents`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InspectorSpec {
    pub mcp_files: Vec<InspectorPath>,
    pub memory_files: Vec<InspectorPath>,
    pub skill_roots: Vec<InspectorPath>,
    pub subagent_roots: Vec<InspectorPath>,
}

impl InspectorSpec {
    pub fn is_empty(&self) -> bool {
        self.mcp_files.is_empty()
            && self.memory_files.is_empty()
            && self.skill_roots.is_empty()
            && self.subagent_roots.is_empty()
    }
}

/// Binary version / ACP probe configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeSpec {
    pub version_args: Vec<String>,
    pub timeout_ms: u64,
}

impl Default for ProbeSpec {
    fn default() -> Self {
        Self {
            version_args: vec!["--version".to_string()],
            timeout_ms: 5_000,
        }
    }
}

/// Complete metadata for one provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderDefinition {
    pub id: ProviderId,
    pub display_name: String,
    pub binary: String,
    pub default_args: Vec<String>,
    pub env_allowlist: Vec<String>,
    pub env_prefix_allowlist: Vec<String>,
    pub env: Vec<(String, String)>,
    pub transport: AgentTransport,
    pub allowed_transports: Vec<AgentTransport>,
    pub default_enabled: bool,
    pub origin: ProviderOrigin,
    pub capability_baseline: CapabilityBaseline,
    pub probe: ProbeSpec,
    pub history: HistorySource,
    pub instructions_file: Option<String>,
    pub session_ops: SessionOpsSupport,
    pub auth_hint: Option<String>,
    pub aliases: Vec<String>,
    pub inspectors: InspectorSpec,
}

impl ProviderDefinition {
    /// Instructions file created by `/init` (defaults to `AGENTS.md`).
    pub fn instructions_file_name(&self) -> &str {
        self.instructions_file.as_deref().unwrap_or("AGENTS.md")
    }

    pub fn supports_transport(&self, transport: AgentTransport) -> bool {
        self.allowed_transports.contains(&transport)
    }

    /// Effective capability snapshot before negotiation: apply configured
    /// overrides on top of the baseline template.
    pub fn baseline_capabilities(&self, locale: Localizer) -> AgentCapabilities {
        let mut capabilities =
            capabilities_for_baseline(&self.id, &self.capability_baseline, locale);
        capabilities.commands = self.capability_baseline.commands.clone();
        capabilities
    }
}

/// Diagnostics entry for an unknown/invalid provider reference in config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownReference {
    /// Config location (for example `agents.enabled`).
    pub location: String,
    pub id: ProviderId,
    pub fatal: bool,
    pub detail: String,
}

/// Profile-merged provider catalog.
#[derive(Debug, Clone)]
pub struct ProviderCatalog {
    entries: BTreeMap<ProviderId, ProviderDefinition>,
}

/// Canonical declaration order of built-in providers (default enable order).
const BUILTIN_ORDER: &[&str] = &[
    ProviderId::CLAUDE,
    ProviderId::CODEX,
    ProviderId::OPENCODE,
    ProviderId::PI,
    ProviderId::OMP,
    ProviderId::ANTIGRAVITY,
    ProviderId::COPILOT,
    ProviderId::QWEN,
    ProviderId::CURSOR,
    ProviderId::KIMI,
    ProviderId::KIRO,
    ProviderId::GOOSE,
];

static BUILTIN: LazyLock<BTreeMap<ProviderId, ProviderDefinition>> =
    LazyLock::new(build_builtin_definitions);

static ALIASES: LazyLock<BTreeMap<String, ProviderId>> = LazyLock::new(build_aliases);

impl ProviderCatalog {
    /// Catalog containing only the built-in provider definitions.
    pub fn builtin() -> &'static BTreeMap<ProviderId, ProviderDefinition> {
        &BUILTIN
    }

    /// Merge built-in definitions with profile overrides and custom providers.
    pub fn effective(profile: &ProfileConfig) -> Self {
        let mut entries = BUILTIN.clone();
        if let Some(providers) = profile
            .agents
            .as_ref()
            .and_then(|agents| agents.providers.as_ref())
        {
            for (raw_id, config) in providers {
                // Built-in overrides only apply to exact canonical ids; alias
                // or malformed keys are reported by `unknown_references` and
                // stay inert.
                if BUILTIN.contains_key(raw_id) {
                    if let Some(definition) = entries.get_mut(raw_id) {
                        apply_profile_overrides(definition, config);
                    }
                    continue;
                }
                // Custom providers fall back to ACP; invalid definitions stay
                // out of the catalog (reported by `unknown_references`).
                if canonical_provider_id(raw_id.as_str()).as_ref() != Some(raw_id) {
                    continue;
                }
                if let Ok(definition) = custom_definition(profile, raw_id) {
                    entries.insert(*raw_id, definition);
                }
            }
        }
        Self { entries }
    }

    pub fn get(&self, id: &ProviderId) -> Option<&ProviderDefinition> {
        self.entries.get(id)
    }

    pub fn entries(&self) -> &BTreeMap<ProviderId, ProviderDefinition> {
        &self.entries
    }

    /// Resolve a user-supplied provider id or alias to a catalog entry id.
    pub fn canonical(&self, raw: &str) -> Option<ProviderId> {
        let id = canonical_provider_id(raw)?;
        self.entries.contains_key(&id).then_some(id)
    }

    /// Enabled providers for `profile` (de-duplicated, configured order).
    pub fn enabled_ids(&self, profile: &ProfileConfig) -> Vec<ProviderId> {
        enabled_ids_with(&self.entries, profile)
    }

    /// Effective default provider for `profile`.
    pub fn default_id(&self, profile: &ProfileConfig) -> ProviderId {
        default_id_with(&self.entries, profile)
    }

    /// Unknown or invalid provider references in `profile`.
    pub fn unknown_references(&self, profile: &ProfileConfig) -> Vec<UnknownReference> {
        let mut refs = Vec::new();
        if let Some(agents) = profile.agents.as_ref() {
            if let Some(enabled) = agents.enabled.as_ref() {
                for raw in enabled {
                    if !self.is_known(raw.as_str()) {
                        refs.push(UnknownReference {
                            location: "agents.enabled".into(),
                            id: *raw,
                            fatal: false,
                            detail: format!("unknown provider `{raw}` in agents.enabled"),
                        });
                    }
                }
            }
            if let Some(default) = agents.default.as_ref()
                && !self.is_known(default.as_str())
            {
                refs.push(UnknownReference {
                    location: "agents.default".into(),
                    id: *default,
                    fatal: true,
                    detail: format!("default provider `{default}` is not defined"),
                });
            }
            if let Some(binaries) = agents.binaries.as_ref() {
                for raw in binaries.keys() {
                    if !self.is_known(raw.as_str()) {
                        refs.push(UnknownReference {
                            location: "agents.binaries".into(),
                            id: *raw,
                            fatal: false,
                            detail: format!("binary override for unknown provider `{raw}`"),
                        });
                    }
                }
            }
            if let Some(providers) = agents.providers.as_ref() {
                for raw in providers.keys() {
                    if BUILTIN.contains_key(raw) {
                        continue;
                    }
                    if raw.as_str() != raw.as_str().trim().to_ascii_lowercase() {
                        refs.push(UnknownReference {
                            location: "agents.providers".into(),
                            id: *raw,
                            fatal: false,
                            detail: format!("custom provider id `{raw}` must be lowercase"),
                        });
                        continue;
                    }
                    if let Some(target) = ALIASES.get(raw.as_str()) {
                        refs.push(UnknownReference {
                            location: "agents.providers".into(),
                            id: *raw,
                            fatal: false,
                            detail: format!(
                                "`{raw}` is an alias for built-in provider `{target}`; configure `{target}` instead"
                            ),
                        });
                        continue;
                    }
                    if let Err(detail) = custom_definition(profile, raw) {
                        refs.push(UnknownReference {
                            location: "agents.providers".into(),
                            id: *raw,
                            fatal: false,
                            detail,
                        });
                    }
                }
            }
        }
        if let Some(defaults) = profile.defaults.as_ref()
            && let Some(agent) = defaults.agent.as_ref()
            && !self.is_known(agent.as_str())
        {
            refs.push(UnknownReference {
                location: "defaults.agent".into(),
                id: *agent,
                fatal: true,
                detail: format!("default provider `{agent}` is not defined"),
            });
        }
        if !self.is_known(profile.agent_kind.as_str()) {
            refs.push(UnknownReference {
                location: "profile.agentKind".into(),
                id: profile.agent_kind,
                fatal: true,
                detail: format!("unknown profile provider `{}`", profile.agent_kind),
            });
        }
        refs
    }

    /// Static capabilities for `id` from this catalog's baseline.
    pub fn static_capabilities(&self, id: &ProviderId, locale: Localizer) -> AgentCapabilities {
        match self.entries.get(id) {
            Some(definition) => definition.baseline_capabilities(locale),
            None => capabilities_for_baseline(id, &CapabilityBaseline::acp(), locale),
        }
    }

    /// Capabilities for an unavailable provider (static option tables plus the
    /// requested availability state), using this catalog's baseline when known.
    pub fn capabilities_from_availability(
        &self,
        id: &ProviderId,
        availability: &crate::domain::AgentAvailability,
        locale: Localizer,
    ) -> AgentCapabilities {
        let mut capabilities = self.static_capabilities(id, locale);
        capabilities.available = availability.available;
        capabilities.unavailable_reason = availability.reason.clone();
        capabilities.streaming = false;
        capabilities.thinking = CapabilitySupport::Unknown;
        capabilities.tool_updates = false;
        capabilities.permission_requests = false;
        capabilities.user_questions = false;
        capabilities.image_input = false;
        capabilities.file_attachments = false;
        capabilities.session_resume = false;
        capabilities.model_selection = false;
        capabilities.effort_selection = false;
        capabilities.mode_selection = false;
        capabilities.plan_updates = false;
        capabilities.diff_updates = false;
        capabilities.usage = false;
        capabilities.subagents = false;
        capabilities.native_extensions = Vec::new();
        capabilities
    }

    fn is_known(&self, raw: &str) -> bool {
        canonical_provider_id(raw).is_some_and(|id| self.entries.contains_key(&id))
    }
}

/// Builtin definition lookup (used by pure kernel helpers before a profile is
/// available).
pub fn builtin_baseline_for(id: &ProviderId) -> Option<&'static CapabilityBaseline> {
    BUILTIN
        .get(id)
        .map(|definition| &definition.capability_baseline)
}

/// Static capabilities for a provider id using the built-in catalog.
pub fn static_capabilities_for(agent: ProviderId, locale: Localizer) -> AgentCapabilities {
    match BUILTIN.get(&agent) {
        Some(definition) => definition.baseline_capabilities(locale),
        None => capabilities_for_baseline(&agent, &CapabilityBaseline::acp(), locale),
    }
}

/// Build a static capability snapshot from a baseline (template + overrides).
pub fn capabilities_for_baseline(
    id: &ProviderId,
    baseline: &CapabilityBaseline,
    locale: Localizer,
) -> AgentCapabilities {
    let template = baseline.template;
    let mut capabilities = AgentCapabilities {
        agent: *id,
        available: true,
        unavailable_reason: None,
        models: models_for_table(baseline.models, locale),
        efforts: efforts_for_table(baseline.efforts, locale),
        streaming: template.streaming,
        thinking: template.thinking,
        tool_updates: template.tool_updates,
        permission_requests: template.permission_requests,
        user_questions: template.user_questions,
        image_input: template.image_input,
        file_attachments: template.file_attachments,
        session_resume: template.session_resume,
        model_selection: template.model_selection,
        effort_selection: template.effort_selection,
        mode_selection: template.mode_selection,
        plan_updates: template.plan_updates,
        diff_updates: template.diff_updates,
        usage: template.usage,
        subagents: template.subagents,
        native_extensions: Vec::new(),
        commands: baseline.commands.clone(),
    };
    baseline.overrides.apply(&mut capabilities);
    capabilities
}

/// Parse/normalize a provider id or alias. Valid custom ids are returned in
/// lowercase slug form.
pub fn canonical_provider_id(raw: &str) -> Option<ProviderId> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if BUILTIN.contains_key(&ProviderId::new(lower.clone())) {
        return Some(ProviderId::new(lower));
    }
    if let Some(target) = ALIASES.get(lower.as_str()) {
        return Some(*target);
    }
    ProviderId::is_valid_slug(&lower).then(|| ProviderId::new(lower))
}

/// Display name for a provider id: built-in display name, else the raw id.
pub fn display_name_for(id: &ProviderId) -> String {
    BUILTIN
        .get(id)
        .map(|definition| definition.display_name.clone())
        .unwrap_or_else(|| id.as_str().to_string())
}

/// Default binary name for a provider id: built-in binary, else the raw id.
pub fn binary_name_for(id: &ProviderId) -> String {
    BUILTIN
        .get(id)
        .map(|definition| definition.binary.clone())
        .unwrap_or_else(|| id.as_str().to_string())
}

/// Default transport for a provider id: built-in default, else ACP.
pub fn default_transport_for(id: &ProviderId) -> AgentTransport {
    BUILTIN
        .get(id)
        .map(|definition| definition.transport)
        .unwrap_or(AgentTransport::AcpStdio)
}

/// De-duplicated list of built-in provider ids in declaration order.
pub fn builtin_ids() -> Vec<ProviderId> {
    BUILTIN_ORDER
        .iter()
        .map(|id| ProviderId::new(*id))
        .collect()
}

/// Built-in providers enabled when a profile has no explicit `agents.enabled`.
pub fn default_enabled_ids() -> Vec<ProviderId> {
    BUILTIN_ORDER
        .iter()
        .map(|id| ProviderId::new(*id))
        .filter(|id| {
            BUILTIN
                .get(id)
                .is_some_and(|definition| definition.default_enabled)
        })
        .collect()
}

/// Enabled provider ids for `profile` using the built-in catalog plus custom
/// definitions in the profile. Shared by `ProviderCatalog` and
/// `ProfileConfig::enabled_agents`.
pub fn enabled_ids_for(profile: &ProfileConfig) -> Vec<ProviderId> {
    let effective = ProviderCatalog::effective(profile);
    enabled_ids_with(&effective.entries, profile)
}

/// Effective default provider for `profile`.
pub fn default_id_for(profile: &ProfileConfig) -> ProviderId {
    let effective = ProviderCatalog::effective(profile);
    default_id_with(&effective.entries, profile)
}

const LEGACY_DEFAULT_ENABLED: [&str; 5] = ["claude", "codex", "opencode", "pi", "omp"];

fn enabled_ids_with(
    entries: &BTreeMap<ProviderId, ProviderDefinition>,
    profile: &ProfileConfig,
) -> Vec<ProviderId> {
    let providers = profile
        .agents
        .as_ref()
        .and_then(|agents| agents.providers.as_ref());
    let is_disabled = |id: &ProviderId| {
        providers
            .and_then(|providers| providers.get(id))
            .and_then(|config| config.enabled)
            == Some(false)
    };
    let mut out: Vec<ProviderId> = Vec::new();
    if let Some(enabled) = profile
        .agents
        .as_ref()
        .and_then(|agents| agents.enabled.as_ref())
    {
        // Profiles created before presets became default-enabled persisted the
        // old auto-generated default list. Treat that legacy prefix as
        // "all current defaults" so newly added built-ins are picked up,
        // while a custom explicit list keeps its exact meaning.
        let legacy_default_prefix = enabled.len() >= LEGACY_DEFAULT_ENABLED.len()
            && enabled
                .iter()
                .zip(LEGACY_DEFAULT_ENABLED.iter())
                .all(|(raw, legacy)| raw.as_str() == *legacy);
        if legacy_default_prefix {
            for raw in BUILTIN_ORDER {
                let id = ProviderId::new(*raw);
                let Some(definition) = entries.get(&id) else {
                    continue;
                };
                if definition.origin == ProviderOrigin::Builtin
                    && definition.default_enabled
                    && !is_disabled(&id)
                    && !out.contains(&id)
                {
                    out.push(id);
                }
            }
        }
        for raw in enabled {
            let Some(id) = canonical_provider_id(raw.as_str()) else {
                continue;
            };
            if entries.contains_key(&id) && !is_disabled(&id) && !out.contains(&id) {
                out.push(id);
            }
        }
        // Custom providers added to an existing profile are enabled by
        // default unless explicitly disabled, even when `agents.enabled`
        // lists the built-ins.
        for definition in entries.values() {
            if definition.origin != ProviderOrigin::Custom {
                continue;
            }
            if !is_disabled(&definition.id) && !out.contains(&definition.id) {
                out.push(definition.id);
            }
        }
        return out;
    }
    for raw in BUILTIN_ORDER {
        let id = ProviderId::new(*raw);
        let Some(definition) = entries.get(&id) else {
            continue;
        };
        if definition.origin != ProviderOrigin::Builtin {
            continue;
        }
        let explicitly_enabled = providers
            .and_then(|providers| providers.get(&id))
            .and_then(|config| config.enabled);
        let include = if definition.default_enabled {
            true
        } else {
            explicitly_enabled == Some(true)
        };
        if include && !is_disabled(&id) && !out.contains(&id) {
            out.push(id);
        }
    }
    // Custom providers are enabled unless explicitly disabled.
    for definition in entries.values() {
        if definition.origin != ProviderOrigin::Custom {
            continue;
        }
        if !is_disabled(&definition.id) && !out.contains(&definition.id) {
            out.push(definition.id);
        }
    }
    out
}

fn default_id_with(
    entries: &BTreeMap<ProviderId, ProviderDefinition>,
    profile: &ProfileConfig,
) -> ProviderId {
    let enabled = enabled_ids_with(entries, profile);
    let known = |raw: &ProviderId| -> Option<ProviderId> {
        let id = canonical_provider_id(raw.as_str())?;
        entries.contains_key(&id).then_some(id)
    };
    if let Some(agent) = profile
        .agents
        .as_ref()
        .and_then(|agents| agents.default.as_ref())
        .and_then(known)
        .filter(|agent| enabled.contains(agent))
    {
        return agent;
    }
    if let Some(agent) = profile
        .defaults
        .as_ref()
        .and_then(|defaults| defaults.agent.as_ref())
        .and_then(known)
        .filter(|agent| enabled.contains(agent))
    {
        return agent;
    }
    let agent_kind =
        canonical_provider_id(profile.agent_kind.as_str()).unwrap_or(profile.agent_kind);
    if enabled.is_empty() || enabled.contains(&agent_kind) {
        return agent_kind;
    }
    enabled[0]
}

fn apply_profile_overrides(definition: &mut ProviderDefinition, config: &ProviderConfig) {
    if let Some(display_name) = config.display_name.as_deref()
        && !display_name.trim().is_empty()
    {
        definition.display_name = display_name.to_string();
    }
    if let Some(binary) = config.binary.as_deref()
        && !binary.trim().is_empty()
    {
        definition.binary = binary.to_string();
    }
    if let Some(args) = config.args.as_ref() {
        definition.default_args = args.clone();
    }
    if let Some(allowlist) = config.env_allowlist.as_ref() {
        definition.env_allowlist.extend(allowlist.iter().cloned());
    }
    if let Some(prefixes) = config.env_prefix_allowlist.as_ref() {
        definition
            .env_prefix_allowlist
            .extend(prefixes.iter().cloned());
    }
    if let Some(env) = config.env.as_ref() {
        for (key, value) in env {
            definition.env.retain(|(existing, _)| existing != key);
            definition.env.push((key.clone(), value.clone()));
        }
    }
    if let Some(probe) = config.probe.as_ref() {
        if let Some(args) = probe.version_args.as_ref() {
            definition.probe.version_args = args.clone();
        }
        if let Some(timeout) = probe.timeout_ms {
            definition.probe.timeout_ms = timeout;
        }
    }
    if let Some(overrides) = config.capability_overrides.as_ref() {
        definition.capability_baseline.overrides =
            definition.capability_baseline.overrides.merge(overrides);
    }
}

fn custom_definition(
    profile: &ProfileConfig,
    id: &ProviderId,
) -> Result<ProviderDefinition, String> {
    if BUILTIN.contains_key(id) {
        return Err(format!("`{id}` is a built-in provider"));
    }
    if ALIASES.contains_key(id.as_str()) {
        return Err(format!("`{id}` is a built-in provider alias"));
    }
    if !ProviderId::is_valid_slug(id.as_str()) {
        return Err(format!(
            "`{id}` is not a valid provider id (expected [a-z0-9][a-z0-9_-]*, max 64 chars)"
        ));
    }
    let config = profile
        .agents
        .as_ref()
        .and_then(|agents| agents.providers.as_ref())
        .and_then(|providers| providers.get(id))
        .ok_or_else(|| format!("`{id}` has no agents.providers.{id} definition"))?;
    let transport = match config.transport.as_deref().map(str::trim) {
        None | Some("") => AgentTransport::AcpStdio,
        Some(raw) => match AgentTransport::parse(raw) {
            Some(AgentTransport::AcpStdio) => AgentTransport::AcpStdio,
            Some(other) => {
                return Err(format!(
                    "custom provider `{id}` uses unsupported transport `{}` (only acp_stdio is configurable; native providers require a compiled adapter)",
                    other.as_str()
                ));
            }
            None => {
                return Err(format!(
                    "custom provider `{id}` has unknown transport `{raw}`"
                ));
            }
        },
    };
    let binary = config
        .binary
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| id.as_str().to_string());
    let display_name = config
        .display_name
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| id.as_str().to_string());
    let mut baseline = CapabilityBaseline::acp();
    if let Some(overrides) = config.capability_overrides.as_ref() {
        baseline.overrides = baseline.overrides.merge(overrides);
    }
    Ok(ProviderDefinition {
        id: *id,
        display_name,
        binary,
        default_args: config.args.clone().unwrap_or_default(),
        env_allowlist: config.env_allowlist.clone().unwrap_or_default(),
        env_prefix_allowlist: config.env_prefix_allowlist.clone().unwrap_or_default(),
        env: config
            .env
            .clone()
            .map(|env| env.into_iter().collect())
            .unwrap_or_default(),
        transport,
        allowed_transports: vec![AgentTransport::AcpStdio],
        default_enabled: true,
        origin: ProviderOrigin::Custom,
        capability_baseline: baseline,
        probe: ProbeSpec {
            version_args: config
                .probe
                .as_ref()
                .and_then(|probe| probe.version_args.clone())
                .unwrap_or_else(|| ProbeSpec::default().version_args),
            timeout_ms: config
                .probe
                .as_ref()
                .and_then(|probe| probe.timeout_ms)
                .unwrap_or_else(|| ProbeSpec::default().timeout_ms),
        },
        history: HistorySource::AcpSessionList,
        instructions_file: None,
        session_ops: SessionOpsSupport::None,
        auth_hint: None,
        aliases: Vec::new(),
        inspectors: InspectorSpec::default(),
    })
}

fn build_aliases() -> BTreeMap<String, ProviderId> {
    let mut aliases = BTreeMap::new();
    for definition in BUILTIN.values() {
        for alias in &definition.aliases {
            aliases.insert(alias.clone(), definition.id);
        }
    }
    aliases
}

const OPENCODE_ENV_ALLOWLIST: &[&str] = &[
    "HOME",
    "PATH",
    "USER",
    "TMPDIR",
    "TEMP",
    "TMP",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "OPENCODE_CONFIG",
    "OPENCODE_CONFIG_DIR",
];

const OMP_ENV_ALLOWLIST: &[&str] = &[
    "HOME",
    "PATH",
    "USER",
    "TMPDIR",
    "TEMP",
    "TMP",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
];

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

fn full_baseline(models: OptionTable, efforts: OptionTable) -> CapabilityBaseline {
    CapabilityBaseline {
        models,
        efforts,
        template: CapabilityTemplate::FULL,
        validation: OptionValidation::Static,
        negotiated: false,
        overrides: CapabilityOverrides::default(),
        commands: CommandCapabilities::bridge_defaults(),
    }
}

fn acp_baseline(template: CapabilityTemplate) -> CapabilityBaseline {
    CapabilityBaseline {
        models: OptionTable::DefaultOnly,
        efforts: OptionTable::DefaultOnly,
        template,
        validation: OptionValidation::Dynamic,
        negotiated: true,
        overrides: CapabilityOverrides::default(),
        commands: CommandCapabilities::acp_defaults(),
    }
}

fn builtin(
    id: &str,
    display_name: &str,
    binary: &str,
    transport: AgentTransport,
    allowed_transports: &[AgentTransport],
    capability_baseline: CapabilityBaseline,
    history: HistorySource,
) -> ProviderDefinition {
    ProviderDefinition {
        id: ProviderId::new(id),
        display_name: display_name.to_string(),
        binary: binary.to_string(),
        default_args: Vec::new(),
        env_allowlist: Vec::new(),
        env_prefix_allowlist: Vec::new(),
        env: Vec::new(),
        transport,
        allowed_transports: allowed_transports.to_vec(),
        default_enabled: true,
        origin: ProviderOrigin::Builtin,
        capability_baseline,
        probe: ProbeSpec::default(),
        history,
        instructions_file: None,
        session_ops: SessionOpsSupport::None,
        auth_hint: None,
        aliases: Vec::new(),
        inspectors: InspectorSpec::default(),
    }
}

struct PresetSpec<'a> {
    id: &'a str,
    display_name: &'a str,
    binary: &'a str,
    args: &'a [&'a str],
    aliases: &'a [&'a str],
    env_allowlist: &'a [&'a str],
    env_prefix_allowlist: &'a [&'a str],
    instructions_file: Option<&'a str>,
    auth_hint: &'a str,
}

fn preset(spec: PresetSpec<'_>) -> ProviderDefinition {
    let mut definition = builtin(
        spec.id,
        spec.display_name,
        spec.binary,
        AgentTransport::AcpStdio,
        &[AgentTransport::AcpStdio],
        acp_baseline(CapabilityTemplate::ACP_CONSERVATIVE),
        HistorySource::AcpSessionList,
    );
    definition.default_args = strings(spec.args);
    definition.default_enabled = true;
    definition.aliases = strings(spec.aliases);
    definition.env_allowlist = strings(spec.env_allowlist);
    definition.env_prefix_allowlist = strings(spec.env_prefix_allowlist);
    definition.instructions_file = spec.instructions_file.map(str::to_string);
    definition.auth_hint = Some(spec.auth_hint.to_string());
    definition
}

fn inspector_paths(spec: &InspectorSpec) -> bool {
    !spec.is_empty()
}

fn apply_provider_metadata(entries: &mut BTreeMap<ProviderId, ProviderDefinition>) {
    use InspectorPath::{Home, Project};
    let configure = |id: &str,
                     inspectors: InspectorSpec,
                     entries: &mut BTreeMap<ProviderId, ProviderDefinition>| {
        if let Some(definition) = entries.get_mut(&ProviderId::new(id)) {
            definition.inspectors = inspectors;
        }
    };
    configure(
        ProviderId::CLAUDE,
        InspectorSpec {
            mcp_files: vec![
                Project(".mcp.json".into()),
                Home(".claude.json".into()),
                Home(".claude/settings.json".into()),
            ],
            memory_files: vec![
                Project("CLAUDE.md".into()),
                Project(".claude/CLAUDE.md".into()),
                Home(".claude/CLAUDE.md".into()),
            ],
            skill_roots: vec![
                Project(".claude/skills".into()),
                Home(".claude/skills".into()),
            ],
            subagent_roots: vec![
                Project(".claude/agents".into()),
                Home(".claude/agents".into()),
            ],
        },
        entries,
    );
    configure(
        ProviderId::CODEX,
        InspectorSpec {
            mcp_files: vec![
                Project(".codex/config.toml".into()),
                Home(".codex/config.toml".into()),
            ],
            memory_files: vec![Project("AGENTS.md".into()), Home(".codex/AGENTS.md".into())],
            skill_roots: vec![
                Project(".codex/skills".into()),
                Home(".codex/skills".into()),
            ],
            subagent_roots: vec![
                Project(".codex/agents".into()),
                Home(".codex/agents".into()),
            ],
        },
        entries,
    );
    configure(
        ProviderId::OPENCODE,
        InspectorSpec {
            mcp_files: vec![
                Project("opencode.json".into()),
                Project(".opencode/opencode.json".into()),
                Home(".config/opencode/opencode.json".into()),
            ],
            memory_files: vec![
                Project("AGENTS.md".into()),
                Project(".opencode/AGENTS.md".into()),
                Home(".config/opencode/AGENTS.md".into()),
            ],
            skill_roots: vec![
                Project(".opencode/skills".into()),
                Project(".agents/skills".into()),
                Home(".config/opencode/skills".into()),
                Home(".agents/skills".into()),
            ],
            subagent_roots: vec![
                Project(".opencode/agents".into()),
                Project(".opencode/agent".into()),
                Home(".config/opencode/agents".into()),
                Home(".config/opencode/agent".into()),
            ],
        },
        entries,
    );
    configure(
        ProviderId::PI,
        InspectorSpec {
            mcp_files: vec![Home(".pi/agent/settings.json".into())],
            memory_files: vec![
                Project("AGENTS.md".into()),
                Home(".pi/agent/AGENTS.md".into()),
            ],
            skill_roots: vec![
                Project(".pi/skills".into()),
                Home(".pi/agent/skills".into()),
            ],
            subagent_roots: vec![
                Project(".pi/agents".into()),
                Home(".pi/agent/agents".into()),
            ],
        },
        entries,
    );
    configure(
        ProviderId::OMP,
        InspectorSpec {
            mcp_files: vec![
                Project(".omp/config.toml".into()),
                Home(".omp/config.toml".into()),
            ],
            memory_files: vec![Project("AGENTS.md".into()), Home(".omp/AGENTS.md".into())],
            skill_roots: vec![Project(".omp/skills".into()), Home(".omp/skills".into())],
            subagent_roots: vec![Project(".omp/agents".into()), Home(".omp/agents".into())],
        },
        entries,
    );
    for definition in entries.values_mut() {
        let mut commands = if definition.transport == AgentTransport::AcpStdio {
            CommandCapabilities::acp_defaults()
        } else {
            CommandCapabilities::bridge_defaults()
        };
        if !definition.inspectors.mcp_files.is_empty() {
            commands.mcp_inspect = CommandSupport::Bridge;
        }
        if !definition.inspectors.memory_files.is_empty() {
            commands.memory_inspect = CommandSupport::Bridge;
        }
        if !definition.inspectors.skill_roots.is_empty() {
            commands.skills_inspect = CommandSupport::Bridge;
        }
        if definition.id == ProviderId::new(ProviderId::PI) {
            commands.compact = CommandSupport::Provider;
            commands.context_stats = CommandSupport::Provider;
            commands.usage_stats = CommandSupport::Provider;
            commands.export_html = CommandSupport::Provider;
            commands.fork = CommandSupport::Provider;
        }
        definition.capability_baseline.commands = commands;
    }
    let _ = inspector_paths;
}

fn build_builtin_definitions() -> BTreeMap<ProviderId, ProviderDefinition> {
    use AgentTransport::{AcpStdio, NativeJsonRpc, NativeStdio};

    let mut entries = BTreeMap::new();

    let mut claude = builtin(
        ProviderId::CLAUDE,
        "Claude Code",
        "claude",
        NativeStdio,
        &[NativeStdio],
        full_baseline(OptionTable::Claude, OptionTable::Claude),
        HistorySource::ClaudeJsonl,
    );
    claude.aliases = strings(&["claude-code", "claude_code", "claude code"]);
    claude.instructions_file = Some("CLAUDE.md".to_string());
    entries.insert(claude.id, claude);

    let codex = builtin(
        ProviderId::CODEX,
        "Codex",
        "codex",
        NativeStdio,
        &[NativeStdio, NativeJsonRpc],
        full_baseline(OptionTable::Codex, OptionTable::Codex),
        HistorySource::CodexJsonl,
    );
    entries.insert(codex.id, codex);

    let mut opencode = builtin(
        ProviderId::OPENCODE,
        "OpenCode",
        "opencode",
        AcpStdio,
        &[AcpStdio],
        acp_baseline(CapabilityTemplate::OPENCODE),
        HistorySource::OpencodeCli,
    );
    opencode.default_args = strings(&["acp"]);
    opencode.aliases = strings(&["open-code"]);
    opencode.env_allowlist = strings(OPENCODE_ENV_ALLOWLIST);
    opencode.env_prefix_allowlist = strings(&["OPENCODE_"]);
    entries.insert(opencode.id, opencode);

    let mut pi = builtin(
        ProviderId::PI,
        "Pi Coding Agent",
        "pi",
        NativeJsonRpc,
        &[NativeJsonRpc, NativeStdio],
        full_baseline(OptionTable::DefaultOnly, OptionTable::DefaultOnly),
        HistorySource::PiJsonl,
    );
    pi.aliases = strings(&["pi-coding-agent"]);
    pi.session_ops = SessionOpsSupport::PiNative;
    entries.insert(pi.id, pi);

    let mut omp = builtin(
        ProviderId::OMP,
        "Oh My Pi",
        "omp",
        AcpStdio,
        &[AcpStdio, NativeStdio],
        acp_baseline(CapabilityTemplate::FULL),
        HistorySource::OmpJsonl,
    );
    omp.default_args = strings(&["--mode", "acp"]);
    omp.aliases = strings(&["oh-my-pi"]);
    omp.env_allowlist = strings(OMP_ENV_ALLOWLIST);
    entries.insert(omp.id, omp);

    for definition in [
        preset(PresetSpec {
            id: ProviderId::ANTIGRAVITY,
            display_name: "Antigravity CLI",
            binary: "agy",
            args: &["acp", "--process-per-session"],
            aliases: &["agy", "antigravity-cli"],
            env_allowlist: &[
                "GOOGLE_API_KEY",
                "GOOGLE_CLOUD_PROJECT",
                "GOOGLE_CLOUD_PROJECT_ID",
                "GOOGLE_CLOUD_LOCATION",
                "GOOGLE_APPLICATION_CREDENTIALS",
            ],
            env_prefix_allowlist: &["GEMINI_"],
            instructions_file: None,
            auth_hint: "Run `agy` once to sign in, or provide Google Cloud credentials.",
        }),
        preset(PresetSpec {
            id: ProviderId::COPILOT,
            display_name: "GitHub Copilot CLI",
            binary: "copilot",
            args: &["--acp", "--stdio"],
            aliases: &["github-copilot", "github-copilot-cli", "copilot-cli"],
            env_allowlist: &[
                "COPILOT_GITHUB_TOKEN",
                "GH_TOKEN",
                "GITHUB_TOKEN",
                "GH_HOST",
                "COPILOT_GH_HOST",
                "COPILOT_HOME",
                "COPILOT_MODEL",
                "COPILOT_PROVIDERS_CONFIG",
                "COPILOT_AUTO_UPDATE",
                "COPILOT_ALLOW_ALL",
                "COPILOT_ASSISTED_APPROVAL",
                "GITHUB_COPILOT_PROMPT_MODE_EXTENSIONS",
            ],
            env_prefix_allowlist: &["COPILOT_PROVIDER_"],
            instructions_file: None,
            auth_hint: "Run `copilot` once to authenticate, or set GH_TOKEN / GITHUB_TOKEN.",
        }),
        preset(PresetSpec {
            id: ProviderId::QWEN,
            display_name: "Qwen Code",
            binary: "qwen",
            args: &["--acp"],
            aliases: &["qwen-code"],
            env_allowlist: &[
                "OPENAI_API_KEY",
                "OPENAI_BASE_URL",
                "OPENAI_MODEL",
                "DASHSCOPE_API_KEY",
                "QWEN_MODEL",
            ],
            env_prefix_allowlist: &["QWEN_"],
            instructions_file: Some("QWEN.md"),
            auth_hint: "Configure Qwen authentication in `qwen` or set OPENAI_API_KEY.",
        }),
        preset(PresetSpec {
            id: ProviderId::CURSOR,
            display_name: "Cursor CLI",
            binary: "cursor-agent",
            args: &["acp"],
            aliases: &["cursor-agent", "cursor-cli"],
            env_allowlist: &["CURSOR_API_KEY", "NO_OPEN_BROWSER"],
            env_prefix_allowlist: &["CURSOR_"],
            instructions_file: None,
            auth_hint: "Run `cursor-agent login` or set CURSOR_API_KEY.",
        }),
        preset(PresetSpec {
            id: ProviderId::KIMI,
            display_name: "Kimi Code CLI",
            binary: "kimi",
            args: &["acp"],
            aliases: &["kimi-code", "kimi-cli"],
            env_allowlist: &["GOOGLE_APPLICATION_CREDENTIALS"],
            env_prefix_allowlist: &["KIMI_", "AWS_"],
            instructions_file: None,
            auth_hint: "Run `kimi` and `/login`, or configure `~/.kimi-code/config.toml`.",
        }),
        preset(PresetSpec {
            id: ProviderId::KIRO,
            display_name: "Kiro CLI",
            binary: "kiro-cli",
            args: &["acp"],
            aliases: &["kiro-cli"],
            env_allowlist: &[],
            env_prefix_allowlist: &["KIRO_"],
            instructions_file: None,
            auth_hint: "Run `kiro-cli login` before starting a session.",
        }),
        preset(PresetSpec {
            id: ProviderId::GOOSE,
            display_name: "Goose",
            binary: "goose",
            args: &["acp"],
            aliases: &[],
            env_allowlist: &[
                "GOOSE_PROVIDER",
                "GOOSE_MODEL",
                "GOOSE_PROVIDER__TYPE",
                "GOOSE_PROVIDER__HOST",
                "GOOSE_PROVIDER__API_KEY",
                "GOOGLE_API_KEY",
                "GEMINI_API_KEY",
                "MISTRAL_API_KEY",
                "DEEPSEEK_API_KEY",
                "OPENROUTER_API_KEY",
                "GROQ_API_KEY",
                "OLLAMA_HOST",
            ],
            env_prefix_allowlist: &["GOOSE_", "AWS_"],
            instructions_file: None,
            auth_hint: "Run `goose configure`, or set GOOSE_PROVIDER and a provider API key.",
        }),
    ] {
        entries.insert(definition.id, definition);
    }

    apply_provider_metadata(&mut entries);
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AgentsConfig, CapabilityOverrides, ProviderConfig};
    use serde_json::json;

    #[test]
    fn builtin_catalog_enables_all_twelve_providers_by_default() {
        assert_eq!(builtin_ids().len(), 12);
        assert_eq!(default_enabled_ids(), builtin_ids());
        let catalog = ProviderCatalog::builtin();
        let antigravity = catalog
            .get(&ProviderId::new("antigravity"))
            .expect("antigravity preset");
        assert_eq!(antigravity.binary, "agy");
        assert_eq!(
            antigravity.default_args,
            vec!["acp", "--process-per-session"]
        );
        assert!(antigravity.default_enabled);
        assert_eq!(antigravity.transport, AgentTransport::AcpStdio);
        assert_eq!(
            catalog
                .get(&ProviderId::new("qwen"))
                .and_then(|definition| definition.instructions_file.as_deref()),
            Some("QWEN.md")
        );
        assert_eq!(
            catalog
                .get(&ProviderId::new("claude"))
                .and_then(|definition| definition.instructions_file.as_deref()),
            Some("CLAUDE.md")
        );
        // Gemini CLI was intentionally dropped from the preset list.
        assert!(!catalog.contains_key(&ProviderId::new("gemini")));
        for preset in [
            "antigravity",
            "copilot",
            "qwen",
            "cursor",
            "kimi",
            "kiro",
            "goose",
        ] {
            let definition = catalog
                .get(&ProviderId::new(preset))
                .unwrap_or_else(|| panic!("missing preset {preset}"));
            assert_eq!(definition.origin, ProviderOrigin::Builtin);
            assert_eq!(definition.transport, AgentTransport::AcpStdio);
            assert_eq!(definition.history, HistorySource::AcpSessionList);
            assert!(definition.capability_baseline.negotiated);
        }
    }

    #[test]
    fn aliases_resolve_to_canonical_provider_ids() {
        assert_eq!(
            ProviderId::parse_canonical("claude-code"),
            Some(ProviderId::new("claude"))
        );
        assert_eq!(
            ProviderId::parse_canonical("oh-my-pi"),
            Some(ProviderId::new("omp"))
        );
        assert_eq!(
            ProviderId::parse_canonical("agy"),
            Some(ProviderId::new("antigravity"))
        );
        assert_eq!(
            ProviderId::parse_canonical("github-copilot"),
            Some(ProviderId::new("copilot"))
        );
        assert_eq!(
            ProviderId::parse_canonical("qwen-code"),
            Some(ProviderId::new("qwen"))
        );
        assert_eq!(
            ProviderId::parse_canonical("cursor-agent"),
            Some(ProviderId::new("cursor"))
        );
        assert_eq!(
            ProviderId::parse_canonical("kimi-cli"),
            Some(ProviderId::new("kimi"))
        );
        assert_eq!(
            ProviderId::parse_canonical("kiro-cli"),
            Some(ProviderId::new("kiro"))
        );
        assert_eq!(
            ProviderId::new("my_agent-1").env_bin_var(),
            "MY_AGENT_1_BIN"
        );
        assert!(ProviderId::parse_canonical("bad slug").is_none());
    }

    #[test]
    fn custom_acp_provider_is_merged_enabled_and_reported() {
        let profile: ProfileConfig = serde_json::from_value(json!({
            "agents": {
                "providers": {
                    "demo-acp": {
                        "displayName": "Demo ACP",
                        "binary": "/usr/local/bin/demo-acp",
                        "args": ["--serve"],
                        "envAllowlist": ["DEMO_KEY"],
                        "envPrefixAllowlist": ["DEMO_"],
                        "capabilityOverrides": { "thinking": "supported", "userQuestions": true }
                    },
                    "qwen": { "enabled": true }
                }
            }
        }))
        .unwrap();
        let catalog = ProviderCatalog::effective(&profile);
        let demo = catalog
            .get(&ProviderId::new("demo-acp"))
            .expect("custom def");
        assert_eq!(demo.origin, ProviderOrigin::Custom);
        assert_eq!(demo.display_name, "Demo ACP");
        assert_eq!(demo.transport, AgentTransport::AcpStdio);
        assert_eq!(demo.default_args, vec!["--serve"]);
        assert_eq!(demo.history, HistorySource::AcpSessionList);
        assert_eq!(
            demo.capability_baseline.overrides.thinking,
            Some(CapabilitySupport::Supported)
        );
        assert_eq!(
            demo.capability_baseline.overrides.user_questions,
            Some(true)
        );

        // Built-in presets and custom providers are enabled by default;
        // explicitly disabled providers stay off.
        let enabled = profile.enabled_agents();
        assert!(enabled.contains(&ProviderId::new("demo-acp")));
        assert!(enabled.contains(&ProviderId::new("qwen")));
        assert!(enabled.contains(&ProviderId::new("cursor")));
        assert!(catalog.unknown_references(&profile).is_empty());

        let disabled: ProfileConfig = serde_json::from_value(json!({
            "agents": {
                "providers": {
                    "cursor": { "enabled": false }
                }
            }
        }))
        .unwrap();
        assert!(
            !disabled
                .enabled_agents()
                .contains(&ProviderId::new("cursor"))
        );
    }

    #[test]
    fn explicit_enabled_list_respects_disable_and_flags_unknown_references() {
        let profile: ProfileConfig = serde_json::from_value(json!({
            "agents": {
                "enabled": ["claude", "ghost", "demo-acp"],
                "default": "missing-default",
                "providers": {
                    "demo-acp": { "transport": "acp_stdio", "binary": "/bin/demo" },
                    "bad-native": { "transport": "native_stdio", "binary": "/bin/bad" }
                }
            }
        }))
        .unwrap();
        let catalog = ProviderCatalog::effective(&profile);
        assert_eq!(
            profile.enabled_agents(),
            vec![ProviderId::new("claude"), ProviderId::new("demo-acp")]
        );
        assert_eq!(profile.default_agent(), ProviderId::new("claude"));
        assert!(catalog.get(&ProviderId::new("bad-native")).is_none());
        let refs = catalog.unknown_references(&profile);
        assert!(
            refs.iter()
                .any(|r| r.location == "agents.enabled" && !r.fatal)
        );
        assert!(
            refs.iter()
                .any(|r| r.location == "agents.default" && r.fatal)
        );
        assert!(refs.iter().any(|r| r.location == "agents.providers"
            && !r.fatal
            && r.id.as_str() == "bad-native"));

        let disabled: ProfileConfig = serde_json::from_value(json!({
            "agents": {
                "providers": {
                    "claude": { "enabled": false },
                    "qwen": { "enabled": true }
                }
            }
        }))
        .unwrap();
        let enabled = disabled.enabled_agents();
        assert!(!enabled.contains(&ProviderId::new("claude")));
        assert!(enabled.contains(&ProviderId::new("qwen")));
    }

    #[test]
    fn legacy_generated_enabled_prefix_picks_up_new_default_agents() {
        let profile: ProfileConfig = serde_json::from_value(json!({
            "agentKind": "claude",
            "agents": {
                "enabled": ["claude", "codex", "opencode", "pi", "omp"],
                "providers": {
                    "demo-acp": { "binary": "/bin/demo" },
                    "cursor": { "enabled": false }
                }
            }
        }))
        .unwrap();
        let enabled = profile.enabled_agents();
        assert!(enabled.contains(&ProviderId::new("qwen")));
        assert!(enabled.contains(&ProviderId::new("demo-acp")));
        assert!(!enabled.contains(&ProviderId::new("cursor")));

        let custom_list: ProfileConfig = serde_json::from_value(json!({
            "agents": { "enabled": ["claude", "opencode"] }
        }))
        .unwrap();
        assert_eq!(
            custom_list.enabled_agents(),
            vec![ProviderId::new("claude"), ProviderId::new("opencode")]
        );
    }

    #[test]
    fn alias_provider_override_keys_are_inert_and_diagnostic() {
        let profile: ProfileConfig = serde_json::from_value(json!({
            "agents": {
                "providers": {
                    "qwen-code": { "binary": "/should/not/apply" }
                }
            }
        }))
        .unwrap();
        let catalog = ProviderCatalog::effective(&profile);
        assert_eq!(
            catalog.get(&ProviderId::new("qwen")).unwrap().binary,
            "qwen"
        );
        let refs = catalog.unknown_references(&profile);
        assert!(
            refs.iter().any(|r| r.location == "agents.providers"
                && !r.fatal
                && r.detail.contains("alias")),
            "{refs:?}"
        );
    }

    #[test]
    fn unknown_default_references_are_fatal_even_without_agents_block() {
        let profile: ProfileConfig =
            serde_json::from_value(json!({ "agentKind": "ghost" })).unwrap();
        let catalog = ProviderCatalog::effective(&profile);
        let refs = catalog.unknown_references(&profile);
        assert!(
            refs.iter()
                .any(|r| r.location == "profile.agentKind" && r.fatal),
            "{refs:?}"
        );

        let profile: ProfileConfig = serde_json::from_value(json!({
            "agentKind": "claude",
            "defaults": { "agent": "ghost" }
        }))
        .unwrap();
        let catalog = ProviderCatalog::effective(&profile);
        let refs = catalog.unknown_references(&profile);
        assert!(
            refs.iter()
                .any(|r| r.location == "defaults.agent" && r.fatal),
            "{refs:?}"
        );
    }

    #[test]
    fn provider_id_preserves_long_unknown_values_exactly() {
        let raw = format!("x-{}", "a".repeat(300));
        let id: ProviderId = serde_json::from_value(json!(raw)).unwrap();
        assert_eq!(id.as_str(), raw);
        assert_eq!(serde_json::to_value(id).unwrap(), json!(raw));
        assert!(ProviderId::new("claude") < ProviderId::new("codex"));
    }

    #[test]
    fn provider_config_overrides_merge_capability_overrides() {
        let profile = ProfileConfig {
            agents: Some(AgentsConfig {
                providers: Some(BTreeMap::from([(
                    ProviderId::new("opencode"),
                    ProviderConfig {
                        capability_overrides: Some(CapabilityOverrides {
                            user_questions: Some(true),
                            ..CapabilityOverrides::default()
                        }),
                        ..ProviderConfig::default()
                    },
                )])),
                ..AgentsConfig::default()
            }),
            ..ProfileConfig::default()
        };
        let catalog = ProviderCatalog::effective(&profile);
        let definition = catalog.get(&ProviderId::new("opencode")).unwrap();
        assert_eq!(
            definition.capability_baseline.overrides.user_questions,
            Some(true)
        );
        let caps = catalog.static_capabilities(&ProviderId::new("opencode"), Localizer::zh());
        assert!(caps.user_questions);
    }
}
