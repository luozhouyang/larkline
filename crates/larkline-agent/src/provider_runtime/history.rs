//! Session catalog and provider-native session operations.

use std::path::{Path, PathBuf};

use larkline_contract::ports::agent::{
    AgentSessionSummary, SessionOperation, SessionOperationOutcome,
};
use larkline_kernel::domain::{AgentError, ProviderId};
use larkline_kernel::provider_catalog::{HistorySource, SessionOpsSupport};

use super::DriverAgentRuntime;

impl DriverAgentRuntime {
    pub(super) async fn session_operation_impl(
        &self,
        provider: ProviderId,
        cwd: &Path,
        native_session_id: Option<&str>,
        model: Option<&str>,
        operation: SessionOperation,
    ) -> Result<SessionOperationOutcome, AgentError> {
        if let Ok(selection) = self.resolve_selection(provider)
            && selection.transport == larkline_kernel::domain::AgentTransport::AcpStdio
            && matches!(
                operation,
                SessionOperation::ProviderCommand { .. }
                    | SessionOperation::SetMode { .. }
                    | SessionOperation::Close
            )
        {
            let spec = crate::acp::runtime::AcpLaunchSpec::from_definition(
                &selection.definition,
                selection.binary,
                selection.launch_args,
            );
            return crate::acp::ops::execute_operation(&spec, cwd, native_session_id, operation)
                .await;
        }
        let session_ops = self
            .state()
            .catalog
            .get(&provider)
            .map(|definition| definition.session_ops)
            .unwrap_or(SessionOpsSupport::None);
        match session_ops {
            SessionOpsSupport::None => Err(AgentError::unsupported(format!(
                "{} does not expose a bridge-native session operation protocol",
                self.display_name(provider)
            ))),
            SessionOpsSupport::PiNative => {
                let selection = self.resolve_selection(provider)?;
                let mut config =
                    crate::native::pi::PiNativeConfig::default().with_binary(selection.binary);
                if !selection.launch_args.is_empty() {
                    config = config.with_args(selection.launch_args);
                }
                crate::native::pi_ops::execute(&config, cwd, native_session_id, model, operation)
                    .await
            }
        }
    }

    pub(super) async fn list_sessions_impl(
        &self,
        provider: ProviderId,
        cwd: &Path,
    ) -> Result<Vec<AgentSessionSummary>, AgentError> {
        if !self.is_enabled(provider) {
            return Err(self.disabled_reason(provider));
        }
        let history = self
            .state()
            .catalog
            .get(&provider)
            .map(|definition| definition.history)
            .ok_or_else(|| {
                AgentError::provider_unavailable(format!("unknown provider `{provider}`"))
            })?;
        let mut sessions = match history {
            HistorySource::None => Vec::new(),
            HistorySource::OpencodeCli => {
                let selection = self.resolve_selection(provider)?;
                crate::native_history::list_opencode_sessions(&selection.binary, cwd).await?
            }
            HistorySource::AcpSessionList => {
                let selection = self.resolve_selection(provider)?;
                let args = if selection.launch_args.is_empty() {
                    selection.definition.default_args.clone()
                } else {
                    selection.launch_args.clone()
                };
                let spec = crate::acp::runtime::AcpLaunchSpec::from_definition(
                    &selection.definition,
                    selection.binary,
                    args,
                );
                crate::acp::list::list_acp_sessions(&spec, cwd).await?
            }
            other => {
                let Some(home) = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
                else {
                    return Ok(Vec::new());
                };
                match other {
                    HistorySource::ClaudeJsonl => {
                        crate::native_history::list_claude_sessions(&home, cwd)
                    }
                    HistorySource::CodexJsonl => {
                        crate::native_history::list_codex_sessions(&home, cwd)
                    }
                    HistorySource::PiJsonl => crate::native_history::list_pi_sessions(&home, cwd),
                    HistorySource::OmpJsonl => crate::native_history::list_omp_sessions(&home, cwd),
                    HistorySource::OpencodeCli
                    | HistorySource::AcpSessionList
                    | HistorySource::None => unreachable!("handled above"),
                }
            }
        };
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
        Ok(sessions)
    }
}
