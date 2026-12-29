//! Agent selection options, capabilities and validation.
//!
//! Capabilities describe which model/effort values an agent offers. Built-in
//! Claude/Codex adapters return the static tables defined here; OpenCode
//! returns dynamic options discovered through ACP. Validation helpers are pure
//! so the `/new` wizard and `/session` commands can reject unknown values on
//! the server without spawning an agent.

use std::fmt;
use std::path::PathBuf;

use larkline_i18n::Localizer;
use serde::{Deserialize, Serialize};

use crate::config::AgentKind;

/// Result of checking whether an adapter's binary is usable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentAvailability {
    pub available: bool,
    pub binary: Option<PathBuf>,
    pub reason: Option<String>,
}

impl AgentAvailability {
    pub fn available(binary: PathBuf) -> Self {
        Self {
            available: true,
            binary: Some(binary),
            reason: None,
        }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            available: false,
            binary: None,
            reason: Some(reason.into()),
        }
    }
}

/// One selectable model or effort option in capability/selection UIs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOption {
    /// `None` means "follow the agent default".
    pub id: Option<String>,
    pub label: String,
    pub is_default: bool,
}

/// Replace localized model/effort labels in a capability snapshot while
/// preserving negotiated flags and any provider-specific options.
pub fn localize_capabilities(
    mut capabilities: AgentCapabilities,
    locale: Localizer,
) -> AgentCapabilities {
    let localized = static_capabilities(capabilities.agent, locale);
    relocalize_options(&mut capabilities.models, &localized.models);
    relocalize_options(&mut capabilities.efforts, &localized.efforts);
    capabilities
}

fn relocalize_options(target: &mut [AgentOption], localized: &[AgentOption]) {
    for option in target {
        if let Some(source) = localized.iter().find(|candidate| candidate.id == option.id) {
            option.label.clone_from(&source.label);
        }
    }
}

/// Protocol/runtime capability support state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CapabilitySupport {
    Unsupported,
    Supported,
    Experimental,
    #[default]
    Unknown,
}

impl CapabilitySupport {
    pub fn is_available(self) -> bool {
        matches!(self, Self::Supported | Self::Experimental)
    }
}

/// Capability snapshot reported by a provider runtime.
///
/// The legacy `agent`/`available`/`models`/`efforts` fields remain populated
/// for existing selection and diagnostics code. New consumers should use the
/// protocol-neutral capability flags negotiated from the runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCapabilities {
    pub agent: AgentKind,
    pub available: bool,
    pub unavailable_reason: Option<String>,
    pub models: Vec<AgentOption>,
    pub efforts: Vec<AgentOption>,
    #[serde(default)]
    pub streaming: bool,
    #[serde(default)]
    pub thinking: CapabilitySupport,
    #[serde(default)]
    pub tool_updates: bool,
    #[serde(default)]
    pub permission_requests: bool,
    #[serde(default)]
    pub user_questions: bool,
    #[serde(default)]
    pub image_input: bool,
    #[serde(default)]
    pub file_attachments: bool,
    #[serde(default)]
    pub session_resume: bool,
    #[serde(default)]
    pub model_selection: bool,
    #[serde(default)]
    pub effort_selection: bool,
    #[serde(default)]
    pub mode_selection: bool,
    #[serde(default)]
    pub plan_updates: bool,
    #[serde(default)]
    pub diff_updates: bool,
    #[serde(default)]
    pub usage: bool,
    #[serde(default)]
    pub subagents: bool,
    #[serde(default)]
    pub native_extensions: Vec<String>,
}

impl AgentCapabilities {
    /// Capabilities for an agent that cannot be used right now.
    ///
    /// Built-in agents still expose their static option lists (marked
    /// unavailable) so callers can explain why; unknown/dynamic agents such as
    /// OpenCode fall back to default-only options until their adapter reports
    /// cached config options.
    pub fn from_availability(
        kind: AgentKind,
        availability: &AgentAvailability,
        locale: Localizer,
    ) -> Self {
        Self {
            agent: kind,
            available: availability.available,
            unavailable_reason: availability.reason.clone(),
            models: static_models(kind, locale),
            efforts: static_efforts(kind, locale),
            streaming: false,
            thinking: CapabilitySupport::Unknown,
            tool_updates: false,
            permission_requests: false,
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
            native_extensions: Vec::new(),
        }
    }

    /// Whether `id` is one of the selectable model ids.
    pub fn has_model(&self, id: &str) -> bool {
        self.models
            .iter()
            .any(|option| option.id.as_deref() == Some(id))
    }

    /// Whether `id` is one of the selectable effort ids.
    pub fn has_effort(&self, id: &str) -> bool {
        self.efforts
            .iter()
            .any(|option| option.id.as_deref() == Some(id))
    }
}

/// Static capability snapshot for a built-in agent, marked available.
///
/// OpenCode has no static model/effort table; this returns its default-only
/// placeholder until the ACP adapter supplies cached config options.
pub fn static_capabilities(agent: AgentKind, locale: Localizer) -> AgentCapabilities {
    AgentCapabilities {
        agent,
        available: true,
        unavailable_reason: None,
        models: static_models(agent, locale),
        efforts: static_efforts(agent, locale),
        streaming: true,
        thinking: if agent == AgentKind::Opencode {
            CapabilitySupport::Unknown
        } else {
            CapabilitySupport::Supported
        },
        tool_updates: true,
        permission_requests: true,
        user_questions: agent != AgentKind::Opencode,
        image_input: agent != AgentKind::Opencode,
        file_attachments: true,
        session_resume: true,
        model_selection: true,
        effort_selection: true,
        mode_selection: agent != AgentKind::Opencode,
        plan_updates: true,
        diff_updates: true,
        usage: true,
        subagents: false,
        native_extensions: Vec::new(),
    }
}

pub fn default_option(locale: Localizer) -> AgentOption {
    AgentOption {
        id: None,
        label: locale.label("kernel.capabilities.default_option"),
        is_default: true,
    }
}

/// Render model/effort options for `/status` and `/doctor` replies.
pub fn format_options(options: &[AgentOption], locale: Localizer) -> String {
    let default_label = locale.label("kernel.capabilities.default_option");
    options
        .iter()
        .map(|option| match option.id.as_deref() {
            Some(id) => format!("`{id}`"),
            None => default_label.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn option(id: &str, label: &str) -> AgentOption {
    AgentOption {
        id: Some(id.into()),
        label: label.into(),
        is_default: false,
    }
}

/// Claude Code models (pinned ids from the TypeScript picker).
pub fn claude_models(locale: Localizer) -> Vec<AgentOption> {
    vec![
        default_option(locale),
        option(
            "claude-opus-4-8",
            &locale.label("kernel.capabilities.claude.model.opus_4_8"),
        ),
        option(
            "claude-opus-4-7",
            &locale.label("kernel.capabilities.claude.model.opus_4_7"),
        ),
        option(
            "claude-sonnet-5",
            &locale.label("kernel.capabilities.claude.model.sonnet_5"),
        ),
        option(
            "claude-sonnet-4-6",
            &locale.label("kernel.capabilities.claude.model.sonnet_4_6"),
        ),
        option(
            "claude-haiku-4-5",
            &locale.label("kernel.capabilities.claude.model.haiku_4_5"),
        ),
        option(
            "opusplan",
            &locale.label("kernel.capabilities.claude.model.opus_plan"),
        ),
    ]
}

/// Codex CLI models.
pub fn codex_models(locale: Localizer) -> Vec<AgentOption> {
    vec![
        default_option(locale),
        option(
            "gpt-5-codex",
            &locale.label("kernel.capabilities.codex.model.gpt_5_codex"),
        ),
        option(
            "gpt-5",
            &locale.label("kernel.capabilities.codex.model.gpt_5"),
        ),
        option("o3", &locale.label("kernel.capabilities.codex.model.o3")),
    ]
}

/// Claude Code `--effort` levels accepted by the installed CLI.
pub fn claude_efforts(locale: Localizer) -> Vec<AgentOption> {
    vec![
        default_option(locale),
        option("low", &locale.label("kernel.capabilities.effort.low")),
        option("medium", &locale.label("kernel.capabilities.effort.medium")),
        option("high", &locale.label("kernel.capabilities.effort.high")),
        option("xhigh", &locale.label("kernel.capabilities.effort.xhigh")),
        option("max", &locale.label("kernel.capabilities.effort.max")),
    ]
}

/// Codex `model_reasoning_effort` levels.
pub fn codex_efforts(locale: Localizer) -> Vec<AgentOption> {
    vec![
        default_option(locale),
        option(
            "minimal",
            &locale.label("kernel.capabilities.effort.minimal"),
        ),
        option("low", &locale.label("kernel.capabilities.effort.low")),
        option("medium", &locale.label("kernel.capabilities.effort.medium")),
        option("high", &locale.label("kernel.capabilities.effort.high")),
        option("xhigh", &locale.label("kernel.capabilities.effort.xhigh")),
    ]
}

/// Static model options for a built-in agent (default-only for OpenCode).
pub fn static_models(kind: AgentKind, locale: Localizer) -> Vec<AgentOption> {
    match kind {
        AgentKind::Claude => claude_models(locale),
        AgentKind::Codex => codex_models(locale),
        AgentKind::Opencode | AgentKind::Pi | AgentKind::Omp => vec![default_option(locale)],
    }
}

/// Static effort options for a built-in agent (default-only for dynamic ACP
/// and native providers until they report options).
pub fn static_efforts(kind: AgentKind, locale: Localizer) -> Vec<AgentOption> {
    match kind {
        AgentKind::Claude => claude_efforts(locale),
        AgentKind::Codex => codex_efforts(locale),
        AgentKind::Opencode | AgentKind::Pi | AgentKind::Omp => vec![default_option(locale)],
    }
}

/// Normalize a user-supplied model/effort value.
///
/// `None`, blank strings and `"default"` (case-insensitive) all mean "follow
/// the default" and normalize to `None`. Other values are trimmed.
pub fn normalize_selection_value(raw: &str) -> Option<String> {
    let value = raw.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("default") {
        None
    } else {
        Some(value.to_string())
    }
}

/// A concrete selection validated against an agent's capabilities.
///
/// `model`/`effort` are `None` when the default option is selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSelectionValidation {
    pub agent: AgentKind,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// Alias for the validated selection returned by [`validate_selection`].
pub type ValidatedSelection = AgentSelectionValidation;

/// Why a requested agent/model/effort selection was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionError {
    AgentUnavailable {
        agent: AgentKind,
        reason: Option<String>,
    },
    UnknownModel {
        agent: AgentKind,
        model: String,
    },
    UnknownEffort {
        agent: AgentKind,
        effort: String,
    },
}

impl SelectionError {
    /// Localized user-facing message for this selection error.
    pub fn localized(&self, locale: Localizer) -> String {
        match self {
            SelectionError::AgentUnavailable { agent, reason } => {
                match reason.as_deref().filter(|r| !r.trim().is_empty()) {
                    Some(reason) => locale.t(
                        "kernel.selection.agent_unavailable_reason",
                        &[("agent", agent.display_name()), ("reason", reason)],
                    ),
                    None => locale.t(
                        "kernel.selection.agent_unavailable",
                        &[("agent", agent.display_name())],
                    ),
                }
            }
            SelectionError::UnknownModel { agent, model } => locale.t(
                "kernel.selection.unknown_model",
                &[("agent", agent.display_name()), ("model", model)],
            ),
            SelectionError::UnknownEffort { agent, effort } => locale.t(
                "kernel.selection.unknown_effort",
                &[("agent", agent.display_name()), ("effort", effort)],
            ),
        }
    }
}

impl fmt::Display for SelectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.localized(Localizer::en()))
    }
}

impl std::error::Error for SelectionError {}

/// Validate a requested selection against `capabilities`.
///
/// `None`/`"default"` select the agent default. Unknown model/effort values
/// and unavailable agents are rejected with an explicit [`SelectionError`];
/// callers (wizard, `/session`) can show it to the user without writing state.
pub fn validate_selection(
    capabilities: &AgentCapabilities,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<ValidatedSelection, SelectionError> {
    if !capabilities.available {
        return Err(SelectionError::AgentUnavailable {
            agent: capabilities.agent,
            reason: capabilities.unavailable_reason.clone(),
        });
    }
    let model = model.and_then(normalize_selection_value);
    if let Some(value) = model.as_deref()
        && !capabilities.has_model(value)
    {
        return Err(SelectionError::UnknownModel {
            agent: capabilities.agent,
            model: value.to_string(),
        });
    }
    let effort = effort.and_then(normalize_selection_value);
    if let Some(value) = effort.as_deref()
        && !capabilities.has_effort(value)
    {
        return Err(SelectionError::UnknownEffort {
            agent: capabilities.agent,
            effort: value.to_string(),
        });
    }
    Ok(AgentSelectionValidation {
        agent: capabilities.agent,
        model,
        effort,
    })
}

/// Result of resolving a persisted selection where stale values fall back to
/// the default instead of failing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackSelection {
    pub selection: ValidatedSelection,
    pub notices: Vec<String>,
}

/// Resolve `model`/`effort` against `capabilities`, falling back to `None`
/// (the agent default) when a value is unknown and returning a notice that
/// callers may show once.
///
/// Unlike [`validate_selection`], this does not reject an unavailable agent:
/// it only checks the option lists, because effective-settings resolution and
/// stale-state migration must still produce a usable default while the binary
/// is being repaired.
pub fn resolve_selection_with_fallback(
    capabilities: &AgentCapabilities,
    model: Option<&str>,
    effort: Option<&str>,
    locale: Localizer,
) -> FallbackSelection {
    let mut notices = Vec::new();
    let model = resolve_option_fallback(
        capabilities,
        model,
        "kernel.selection.model_fallback",
        locale,
        |caps, value| caps.has_model(value),
        &mut notices,
    );
    let effort = resolve_option_fallback(
        capabilities,
        effort,
        "kernel.selection.effort_fallback",
        locale,
        |caps, value| caps.has_effort(value),
        &mut notices,
    );
    FallbackSelection {
        selection: AgentSelectionValidation {
            agent: capabilities.agent,
            model,
            effort,
        },
        notices,
    }
}

fn resolve_option_fallback(
    capabilities: &AgentCapabilities,
    raw: Option<&str>,
    notice_key: &str,
    locale: Localizer,
    is_valid: impl Fn(&AgentCapabilities, &str) -> bool,
    notices: &mut Vec<String>,
) -> Option<String> {
    let value = raw.and_then(normalize_selection_value)?;
    if is_valid(capabilities, &value) {
        Some(value)
    } else {
        notices.push(locale.t(
            notice_key,
            &[
                ("value", value.as_str()),
                ("agent", capabilities.agent.display_name()),
            ],
        ));
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_claude_and_codex_tables_include_defaults_and_known_values() {
        let locale = Localizer::zh();
        for options in [
            claude_models(locale),
            codex_models(locale),
            claude_efforts(locale),
            codex_efforts(locale),
        ] {
            assert!(options[0].is_default);
            assert_eq!(options[0].id, None);
            assert!(!options[0].label.is_empty());
            assert!(options[1..].iter().all(|option| !option.is_default
                && option.id.as_deref().is_some_and(|id| !id.is_empty())));
        }
        assert!(
            claude_models(locale)
                .iter()
                .any(|option| option.id.as_deref() == Some("claude-sonnet-5"))
        );
        assert!(
            claude_models(locale)
                .iter()
                .any(|option| option.id.as_deref() == Some("opusplan"))
        );
        assert!(
            codex_models(locale)
                .iter()
                .any(|option| option.id.as_deref() == Some("gpt-5-codex"))
        );
        assert!(
            claude_efforts(locale)
                .iter()
                .any(|option| option.id.as_deref() == Some("max"))
        );
        assert!(
            codex_efforts(locale)
                .iter()
                .any(|option| option.id.as_deref() == Some("minimal"))
        );
        assert!(
            !codex_efforts(locale)
                .iter()
                .any(|option| option.id.as_deref() == Some("max"))
        );

        let opencode = static_capabilities(AgentKind::Opencode, locale);
        assert_eq!(opencode.models.len(), 1);
        assert!(opencode.models[0].is_default);
        assert_eq!(opencode.efforts.len(), 1);
        assert!(opencode.efforts[0].is_default);

        assert_eq!(
            claude_models(Localizer::zh())[0].label,
            "跟随默认（不指定）"
        );
        assert_eq!(
            claude_models(Localizer::en())[0].label,
            "Follow default (unspecified)"
        );
        assert_eq!(claude_models(Localizer::en())[1].label, "Opus 4.8 (latest)");
    }

    #[test]
    fn capabilities_from_unavailable_availability_keep_static_options() {
        let availability = AgentAvailability::unavailable("binary missing");
        let caps =
            AgentCapabilities::from_availability(AgentKind::Claude, &availability, Localizer::zh());
        assert_eq!(caps.agent, AgentKind::Claude);
        assert!(!caps.available);
        assert_eq!(caps.unavailable_reason.as_deref(), Some("binary missing"));
        assert!(caps.has_model("claude-sonnet-5"));
        assert!(caps.has_effort("high"));
    }

    #[test]
    fn validate_selection_accepts_default_and_known_values() {
        let caps = static_capabilities(AgentKind::Claude, Localizer::zh());
        let default = validate_selection(&caps, None, None).unwrap();
        assert_eq!(default.agent, AgentKind::Claude);
        assert_eq!(default.model, None);
        assert_eq!(default.effort, None);

        let default = validate_selection(&caps, Some("default"), Some("DEFAULT")).unwrap();
        assert_eq!(default.model, None);
        assert_eq!(default.effort, None);

        let empty = validate_selection(&caps, Some("  "), Some("")).unwrap();
        assert_eq!(empty.model, None);
        assert_eq!(empty.effort, None);

        let chosen = validate_selection(&caps, Some("claude-sonnet-5"), Some("high")).unwrap();
        assert_eq!(chosen.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(chosen.effort.as_deref(), Some("high"));
    }

    #[test]
    fn validate_selection_rejects_unknown_model_and_effort() {
        let caps = static_capabilities(AgentKind::Claude, Localizer::zh());

        let err = validate_selection(&caps, Some("no-such-model"), None).unwrap_err();
        assert!(matches!(
            &err,
            SelectionError::UnknownModel { agent, model }
                if *agent == AgentKind::Claude && model == "no-such-model"
        ));
        assert!(err.to_string().contains("no-such-model"), "{err}");

        let err = validate_selection(&caps, None, Some("turbo")).unwrap_err();
        assert!(matches!(
            &err,
            SelectionError::UnknownEffort { agent, effort }
                if *agent == AgentKind::Claude && effort == "turbo"
        ));
        assert!(err.to_string().contains("turbo"), "{err}");
    }

    #[test]
    fn validate_selection_rejects_unavailable_agent_with_reason() {
        let availability = AgentAvailability::unavailable("binary not found");
        let mut caps =
            AgentCapabilities::from_availability(AgentKind::Codex, &availability, Localizer::zh());
        let err = validate_selection(&caps, None, None).unwrap_err();
        assert!(matches!(
            &err,
            SelectionError::AgentUnavailable { agent, reason }
                if *agent == AgentKind::Codex
                    && reason.as_deref() == Some("binary not found")
        ));
        assert!(err.to_string().contains("binary not found"), "{err}");
        assert!(err.to_string().contains("Codex"), "{err}");

        caps.available = true;
        caps.unavailable_reason = None;
        assert!(validate_selection(&caps, None, None).is_ok());
    }

    #[test]
    fn fallback_selection_drops_unknown_values_with_notices() {
        let locale = Localizer::zh();
        let caps = static_capabilities(AgentKind::Codex, locale);
        let result =
            resolve_selection_with_fallback(&caps, Some("gone"), Some("gone-effort"), locale);
        assert_eq!(result.selection.agent, AgentKind::Codex);
        assert_eq!(result.selection.model, None);
        assert_eq!(result.selection.effort, None);
        assert_eq!(result.notices.len(), 2, "{:?}", result.notices);
        assert!(result.notices.iter().any(|notice| notice.contains("gone")));
        assert!(
            result
                .notices
                .iter()
                .any(|notice| notice.contains("gone-effort"))
        );

        let result = resolve_selection_with_fallback(&caps, Some("gpt-5"), Some("high"), locale);
        assert_eq!(result.selection.model.as_deref(), Some("gpt-5"));
        assert_eq!(result.selection.effort.as_deref(), Some("high"));
        assert!(result.notices.is_empty(), "{:?}", result.notices);

        // Defaults and unavailable agents do not produce notices.
        let result = resolve_selection_with_fallback(&caps, Some("default"), None, locale);
        assert_eq!(result.selection.model, None);
        assert!(result.notices.is_empty(), "{:?}", result.notices);

        let mut unavailable = caps.clone();
        unavailable.available = false;
        unavailable.unavailable_reason = Some("missing".into());
        let result =
            resolve_selection_with_fallback(&unavailable, Some("gpt-5"), Some("high"), locale);
        assert_eq!(result.selection.model.as_deref(), Some("gpt-5"));
        assert_eq!(result.selection.effort.as_deref(), Some("high"));
        assert!(result.notices.is_empty(), "{:?}", result.notices);
    }

    #[test]
    fn normalize_selection_value_treats_default_and_blank_as_none() {
        assert_eq!(normalize_selection_value(""), None);
        assert_eq!(normalize_selection_value("   "), None);
        assert_eq!(normalize_selection_value("default"), None);
        assert_eq!(normalize_selection_value(" Default "), None);
        assert_eq!(normalize_selection_value(" high ").as_deref(), Some("high"));
    }
    #[test]
    fn localize_capabilities_relabels_options_without_losing_negotiated_flags() {
        let mut caps = static_capabilities(AgentKind::Claude, Localizer::zh());
        caps.image_input = true;
        caps.native_extensions = vec!["claude.custom".into()];
        let relocalized = localize_capabilities(caps, Localizer::en());
        assert!(relocalized.image_input);
        assert_eq!(
            relocalized.native_extensions,
            vec!["claude.custom".to_string()]
        );
        let expected = static_capabilities(AgentKind::Claude, Localizer::en());
        assert_eq!(relocalized.models[0].label, expected.models[0].label);
        assert_eq!(relocalized.efforts[0].label, expected.efforts[0].label);
    }
}
