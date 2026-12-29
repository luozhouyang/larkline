//! Claude Code native (stdio, `stream-json`) provider driver.
//!
//! Preserves the existing Claude Code launch arguments, permission mode,
//! approval control protocol, model/effort selection, session resume and
//! image-in-prompt behavior while exposing them through the unified
//! [`AgentDriver`](larkline_contract::ports::agent_driver::AgentDriver) port.

use std::path::{Path, PathBuf};

use async_trait::async_trait;

use larkline_contract::ports::agent_driver::DriverContext;
use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::AgentCapabilities;
use larkline_kernel::domain::error::AgentErrorKind;
use larkline_kernel::domain::permission::{ClaudePermissionMode, RunPermissions};
use larkline_kernel::domain::runtime::{AgentTransport, ProviderDescriptor};
use larkline_kernel::domain::{AgentError, ProviderId};

use crate::claude::{ClaudeArgsInput, build_claude_args, user_message_json};
use crate::event_context::EventContext;
use crate::prompt::build_bridge_system_prompt;

use super::{
    LineRun, NativeLineDriver, NativeProvider, NativeTranslator, NativeTurnPlan, PreparedNativeRun,
    SpawnedProcess, TempFile, append_images_to_prompt,
};

pub const CLAUDE_PROVIDER_ID: &str = ProviderId::CLAUDE;

/// Configuration for the Claude Code native driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeNativeConfig {
    /// Claude binary (default: `claude`). Can be overridden for tests or
    /// non-standard installations.
    pub binary: PathBuf,
    /// Extra CLI arguments appended after the generated Claude arguments.
    pub extra_args: Vec<String>,
    /// Whether the native driver is allowed to use the control protocol for
    /// permission prompts (still gated by resolved permissions).
    pub approvals: bool,
    /// Explicit Claude permission mode override. When `None`, the mode comes
    /// from [`RunPermissions::claude_permission_mode`].
    pub permission_mode: Option<ClaudePermissionMode>,
    pub transport: AgentTransport,
}

impl Default for ClaudeNativeConfig {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("claude"),
            extra_args: Vec::new(),
            approvals: true,
            permission_mode: None,
            transport: AgentTransport::NativeStdio,
        }
    }
}

impl ClaudeNativeConfig {
    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary = binary.into();
        self
    }

    pub fn with_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.extra_args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_extra_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.extra_args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_approvals(mut self, approvals: bool) -> Self {
        self.approvals = approvals;
        self
    }

    pub fn with_permission_mode(mut self, mode: ClaudePermissionMode) -> Self {
        self.permission_mode = Some(mode);
        self
    }

    pub fn with_transport(mut self, transport: AgentTransport) -> Self {
        self.transport = transport;
        self
    }

    /// Resolve effective permissions for one session.
    pub fn effective_permissions(&self, base: RunPermissions) -> RunPermissions {
        let mut permissions = base;
        if let Some(mode) = self.permission_mode {
            permissions.claude_permission_mode = Some(mode);
        }
        permissions
    }

    pub fn descriptor(&self) -> ProviderDescriptor {
        ProviderDescriptor {
            id: ProviderId::new(CLAUDE_PROVIDER_ID),
            display_name: AgentKind::Claude.display_name().into(),
            version: None,
            transport: self.transport,
            binary: self.binary.clone(),
        }
    }

    pub fn capabilities_snapshot(&self) -> AgentCapabilities {
        claude_capabilities(larkline_i18n::Localizer::default())
    }
}

/// Static capability snapshot for Claude Code with native protocol metadata.
///
/// All model/effort tables and boolean flags come from the shared static
/// Claude capability table; native-only protocol details are exposed through
/// `native_extensions` instead of altering top-level semantics.
pub fn claude_capabilities(locale: larkline_i18n::Localizer) -> AgentCapabilities {
    let mut caps =
        larkline_kernel::domain::capabilities::static_capabilities(AgentKind::Claude, locale);
    caps.native_extensions = vec![
        "claude.stream_json".into(),
        "claude.partial_messages".into(),
        "claude.control_protocol".into(),
        "claude.permission_prompt_tool".into(),
        "claude.permission_suggestions".into(),
        "claude.ask_user_question".into(),
        "claude.session_resume".into(),
    ];
    caps
}

/// Build Claude CLI arguments for a native run. Kept pure so argument
/// construction can be verified without spawning a process.
#[allow(clippy::too_many_arguments)]
pub fn claude_native_args(
    permissions: RunPermissions,
    model: Option<&str>,
    effort: Option<&str>,
    session_id: Option<&str>,
    system_prompt_file: Option<&Path>,
    approvals: bool,
    extra_args: &[String],
) -> Vec<String> {
    let approvals = approvals && permissions.claude_approvals_enabled();
    let mut args = build_claude_args(&ClaudeArgsInput {
        permission_mode: Some(permissions.claude_permission_mode().as_str()),
        system_prompt_file,
        session_id,
        model,
        effort,
        stream_json_input: approvals,
        permission_prompt_tool: approvals,
    });
    args.extend(extra_args.iter().cloned());
    args
}

pub type ClaudeNativeDriver = NativeLineDriver<ClaudeNativeConfig>;

#[async_trait]
impl NativeProvider for ClaudeNativeConfig {
    fn kind(&self) -> AgentKind {
        AgentKind::Claude
    }

    fn descriptor(&self) -> ProviderDescriptor {
        ClaudeNativeConfig::descriptor(self)
    }

    fn capabilities(&self, context: &DriverContext) -> AgentCapabilities {
        claude_capabilities(larkline_i18n::Localizer::new(context.display_locale))
    }

    fn session_transport(&self, _permissions: &RunPermissions) -> AgentTransport {
        self.transport
    }

    async fn prepare_turn(
        &self,
        plan: &NativeTurnPlan,
    ) -> Result<Box<dyn PreparedNativeRun>, AgentError> {
        let permissions = self.effective_permissions(plan.permissions);
        let session_approvals = plan
            .config_options
            .get("approvals")
            .map(|value| {
                !matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "false" | "off" | "0" | "never"
                )
            })
            .unwrap_or(true);
        let approvals =
            self.approvals && session_approvals && permissions.claude_approvals_enabled();

        let system_prompt = build_bridge_system_prompt(None);
        let system_prompt_file = TempFile::new(&system_prompt)?;
        let prompt = append_images_to_prompt(&plan.prompt, &plan.images);
        let args = claude_native_args(
            permissions,
            plan.model.as_deref(),
            plan.effort.as_deref(),
            plan.native_session_id.as_deref(),
            Some(&system_prompt_file.path),
            approvals,
            &self.extra_args,
        );

        let mut process = SpawnedProcess::spawn(&self.binary, &args, &plan.cwd)?;
        if approvals {
            process.write_line(&user_message_json(&prompt))?;
        } else {
            process.write_raw(&prompt)?;
            process.close_stdin();
        }
        let context = EventContext {
            session_id: plan.session_id.clone(),
            agent_session_id: plan.agent_session_id.clone(),
            turn_id: plan.turn_id.clone(),
            provider_id: plan.provider_id.clone(),
            display_locale: plan.context.display_locale,
        };
        let translator = NativeTranslator::new(AgentKind::Claude)?;
        Ok(Box::new(LineRun::new(
            process,
            translator,
            Some(system_prompt_file),
            context,
        )))
    }
}

/// Validate that a session can use the Claude native driver.
pub fn ensure_claude_transport(transport: AgentTransport) -> Result<(), AgentError> {
    if transport == AgentTransport::NativeStdio {
        Ok(())
    } else {
        Err(AgentError::with_kind(
            AgentErrorKind::Unsupported,
            format!(
                "claude native driver does not support {}",
                transport.as_str()
            ),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use larkline_kernel::domain::permission::AccessMode;

    fn permissions(access: AccessMode) -> RunPermissions {
        RunPermissions {
            default_access: access,
            max_access: access,
            claude_permission_mode: None,
        }
    }

    fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.windows(2)
            .find(|window| window[0] == flag)
            .map(|window| window[1].as_str())
    }

    #[test]
    fn claude_args_preserve_permission_mode_model_effort_resume_and_extra_args() {
        let args = claude_native_args(
            permissions(AccessMode::Workspace),
            Some("claude-sonnet-5"),
            Some("high"),
            Some("sess-123"),
            Some(Path::new("/tmp/system.md")),
            true,
            &["--debug".to_string()],
        );
        assert_eq!(arg_after(&args, "--permission-mode"), Some("acceptEdits"));
        assert_eq!(arg_after(&args, "--model"), Some("claude-sonnet-5"));
        assert_eq!(arg_after(&args, "--effort"), Some("high"));
        assert_eq!(arg_after(&args, "--resume"), Some("sess-123"));
        assert_eq!(
            arg_after(&args, "--append-system-prompt-file"),
            Some("/tmp/system.md")
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--input-format", "stream-json"])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--permission-prompt-tool", "stdio"])
        );
        assert_eq!(args.last().map(String::as_str), Some("--debug"));
    }

    #[test]
    fn claude_args_keep_plain_stdin_when_permissions_do_not_ask() {
        let args = claude_native_args(
            permissions(AccessMode::Full),
            None,
            None,
            None,
            None,
            true,
            &[],
        );
        assert_eq!(
            arg_after(&args, "--permission-mode"),
            Some("bypassPermissions")
        );
        assert!(!args.iter().any(|arg| arg == "--input-format"));
        assert!(!args.iter().any(|arg| arg == "--permission-prompt-tool"));
    }

    #[test]
    fn claude_config_builds_descriptor_and_capabilities() {
        let config = ClaudeNativeConfig::default()
            .with_binary("/opt/claude")
            .with_permission_mode(ClaudePermissionMode::Plan);
        assert_eq!(config.binary, PathBuf::from("/opt/claude"));
        let descriptor = config.descriptor();
        assert_eq!(descriptor.id.as_str(), "claude");
        assert_eq!(descriptor.display_name, "Claude Code");
        assert_eq!(descriptor.transport, AgentTransport::NativeStdio);
        assert_eq!(descriptor.binary, PathBuf::from("/opt/claude"));

        let caps = config.capabilities_snapshot();
        assert_eq!(caps.agent, AgentKind::Claude);
        assert!(caps.has_model("claude-sonnet-5"));
        assert!(caps.has_effort("max"));
        assert!(caps.permission_requests);
        assert!(caps.user_questions);
        assert!(caps.image_input);
        assert!(caps.session_resume);
        assert!(
            caps.native_extensions
                .contains(&"claude.control_protocol".into())
        );

        let effective = config.effective_permissions(permissions(AccessMode::Workspace));
        assert_eq!(
            effective.claude_permission_mode(),
            ClaudePermissionMode::Plan
        );
        // Plan mode does not ask for approval.
        assert!(!effective.claude_approvals_enabled());
    }

    #[test]
    fn claude_capabilities_keep_static_tables() {
        let caps = claude_capabilities(larkline_i18n::Localizer::default());
        assert!(
            caps.models
                .iter()
                .any(|o| o.id.as_deref() == Some("opusplan"))
        );
        assert!(
            caps.efforts
                .iter()
                .any(|o| o.id.as_deref() == Some("xhigh"))
        );
        assert_eq!(caps.agent, AgentKind::Claude);
    }
}
