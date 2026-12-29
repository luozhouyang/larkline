//! Real ACP `initialize` handshake probe used by `larkline doctor`.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use larkline_i18n::Localizer;
use larkline_kernel::domain::{AgentCapabilities, AgentError};

use crate::acp::runtime::{AcpLaunchSpec, acp_error_to_agent_error, map_initialize_capabilities};
use crate::acp_client::{AcpRuntime, AcpServerRequestHandler};

/// Declines any agent-initiated permission/elicitation request during a probe.
struct ProbeRequestHandler;

#[async_trait]
impl AcpServerRequestHandler for ProbeRequestHandler {}

/// Result of a successful ACP `initialize` handshake.
#[derive(Debug, Clone)]
pub struct AcpProbeReport {
    pub agent_name: Option<String>,
    pub agent_version: Option<String>,
    pub protocol_version: String,
    pub capabilities: AgentCapabilities,
    pub auth_method_count: usize,
}

/// Spawn the ACP agent and perform `initialize` with a bounded timeout.
///
/// The child process is always closed before returning. No prompt is sent and
/// every agent-initiated request is declined.
pub async fn probe_acp_initialize(
    spec: &AcpLaunchSpec,
    cwd: &Path,
    timeout: Duration,
    locale: Localizer,
) -> Result<AcpProbeReport, AgentError> {
    let options = spec
        .spawn_options(Some(&cwd.to_path_buf()))
        .initialize_timeout(timeout);
    let runtime = AcpRuntime::start(options, Arc::new(ProbeRequestHandler))
        .await
        .map_err(acp_error_to_agent_error)?;
    let result = report_from_runtime(&runtime, spec, locale);
    let _ = runtime.close().await;
    result
}

fn report_from_runtime(
    runtime: &AcpRuntime,
    spec: &AcpLaunchSpec,
    locale: Localizer,
) -> Result<AcpProbeReport, AgentError> {
    let Some(initialize) = runtime.initialize_response() else {
        return Err(AgentError::protocol(
            "ACP agent did not return an initialize response",
        ));
    };
    let capabilities = map_initialize_capabilities(
        spec.provider_id,
        &spec.capability_baseline,
        &spec.binary,
        &initialize,
        &spec.capability_overrides,
        locale,
    );
    Ok(AcpProbeReport {
        agent_name: initialize
            .agent_info
            .as_ref()
            .map(|info| info.title.clone().unwrap_or_else(|| info.name.clone())),
        agent_version: initialize
            .agent_info
            .as_ref()
            .map(|info| info.version.clone()),
        protocol_version: format!("{}", initialize.protocol_version),
        capabilities,
        auth_method_count: initialize.auth_methods.len(),
    })
}
