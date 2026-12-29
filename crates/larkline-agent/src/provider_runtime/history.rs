//! Native session catalog and provider-specific session operations.

use std::path::{Path, PathBuf};

use larkline_contract::ports::agent::{
    AgentSessionSummary, SessionOperation, SessionOperationOutcome,
};
use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::AgentError;

use super::DriverAgentRuntime;

impl DriverAgentRuntime {
    pub(super) async fn session_operation_impl(
        &self,
        kind: AgentKind,
        cwd: &Path,
        native_session_id: Option<&str>,
        model: Option<&str>,
        operation: SessionOperation,
    ) -> Result<SessionOperationOutcome, AgentError> {
        if kind != AgentKind::Pi {
            return Err(AgentError::unsupported(format!(
                "{} does not expose a bridge-native session operation protocol",
                kind.display_name()
            )));
        }
        let selection = self.resolve_selection(AgentKind::Pi)?;
        let mut config =
            crate::native::pi::PiNativeConfig::default().with_binary(selection.binary.clone());
        if !selection.launch_args.is_empty() {
            config = config.with_args(selection.launch_args.clone());
        }
        crate::native::pi_ops::execute(&config, cwd, native_session_id, model, operation).await
    }

    pub(super) async fn list_sessions_impl(
        &self,
        kind: AgentKind,
        cwd: &Path,
    ) -> Result<Vec<AgentSessionSummary>, AgentError> {
        if !self.is_enabled(kind) {
            return Err(self.disabled_reason(kind));
        }
        let mut sessions = if kind == AgentKind::Opencode {
            let selection = self.resolve_selection(kind)?;
            crate::native_history::list_opencode_sessions(&selection.binary, cwd).await?
        } else {
            let Some(home) = std::env::var_os("HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
            else {
                return Ok(Vec::new());
            };
            match kind {
                AgentKind::Claude => crate::native_history::list_claude_sessions(&home, cwd),
                AgentKind::Codex => crate::native_history::list_codex_sessions(&home, cwd),
                AgentKind::Pi => crate::native_history::list_pi_sessions(&home, cwd),
                AgentKind::Omp => crate::native_history::list_omp_sessions(&home, cwd),
                AgentKind::Opencode => unreachable!("handled above"),
            }
        };
        sessions.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
        Ok(sessions)
    }
}
