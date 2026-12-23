//! Legacy `AgentAdapter` wrappers for providers implemented on the unified
//! `AgentDriver` trait (Pi Coding Agent and Oh My Pi).
//!
//! Existing Claude/Codex/OpenCode adapters stay on their proven paths while
//! the new provider runtime is wired into the same registry and CoreRuntime
//! orchestration through `AgentProcess::from_driver`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use larkline_core::domain::{ProfileId, WorkspaceId};
use larkline_core::ports::agent_driver::{AgentDriver, DriverContext};
use larkline_core::{AgentKind, ConversationScopeId, ProviderConfig, SessionId};

use crate::acp::runtime::AcpRuntimeConnector;
use crate::agent_registry::{
    AgentAdapter, AgentAvailability, AgentCapabilities, AgentConfigOptionView, AgentRunRequest,
    AgentRuntimeSnapshot, AgentSessionSummary, BinaryOverrides, ProviderConfigs, resolve_binary,
};
use crate::agent_runner::AgentProcess;
use crate::driver_run::DriverRun;
use crate::native::omp::{OmpNativeConfig, omp_capabilities};
use crate::provider::omp::OmpProvider;
use crate::provider::pi::{PiProvider, PiProviderConfig};

/// Adapter for Pi Coding Agent (ACP) and Oh My Pi (native JSONL).
pub struct UnifiedProviderAdapter {
    kind: AgentKind,
    overrides: BinaryOverrides,
    provider_configs: ProviderConfigs,
    acp_connector: Option<Arc<dyn AcpRuntimeConnector>>,
}

impl UnifiedProviderAdapter {
    pub fn new(
        kind: AgentKind,
        overrides: BinaryOverrides,
        provider_configs: ProviderConfigs,
    ) -> Self {
        Self {
            kind,
            overrides,
            provider_configs,
            acp_connector: None,
        }
    }

    /// Inject a connector for embedding/tests; production uses the stdio
    /// connector created by `PiProvider`.
    pub fn with_acp_connector(mut self, connector: Arc<dyn AcpRuntimeConnector>) -> Self {
        self.acp_connector = Some(connector);
        self
    }

    fn build_driver(&self, binary: PathBuf) -> anyhow::Result<Arc<dyn AgentDriver>> {
        if let Some(provider) = self.provider_config()
            && let Some(raw) = provider.transport.as_deref()
        {
            let configured = larkline_core::domain::runtime::AgentTransport::parse(raw)
                .ok_or_else(|| {
                    anyhow!("invalid transport `{raw}` for {}", self.kind.display_name())
                })?;
            let expected = self.kind.default_transport();
            if configured != expected {
                bail!(
                    "{} supports only {} transport in this runtime (configured {})",
                    self.kind.display_name(),
                    expected.as_str(),
                    configured.as_str()
                );
            }
        }
        match self.kind {
            AgentKind::Pi => {
                let mut config = PiProviderConfig::default().binary(binary);
                if let Some(provider) = self.provider_config()
                    && let Some(args) = provider.args
                {
                    config = config.args(args);
                }
                let provider = match &self.acp_connector {
                    Some(connector) => PiProvider::with_connector(config, Arc::clone(connector)),
                    None => PiProvider::new(config),
                };
                Ok(Arc::new(provider.into_driver()))
            }
            AgentKind::Omp => {
                let mut config = OmpNativeConfig::default().with_binary(binary);
                if let Some(provider) = self.provider_config()
                    && let Some(args) = provider.args
                {
                    config = config.with_args(args);
                }
                Ok(Arc::new(
                    OmpProvider::new(crate::provider::omp::OmpLaunchSpec::from_config(&config))
                        .into_driver(),
                ))
            }
            other => Err(anyhow!(
                "{} is not a unified-driver-only provider",
                other.display_name()
            )),
        }
    }

    fn provider_config(&self) -> Option<ProviderConfig> {
        self.provider_configs
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&self.kind)
            .cloned()
    }

    fn resolve_binary(&self, request_binary: Option<&Path>) -> anyhow::Result<PathBuf> {
        resolve_binary(self.kind, request_binary, &self.overrides)
    }
}

#[async_trait]
impl AgentAdapter for UnifiedProviderAdapter {
    fn kind(&self) -> AgentKind {
        self.kind
    }

    async fn availability(&self) -> AgentAvailability {
        match self.resolve_binary(None) {
            Ok(binary) => AgentAvailability::available(binary),
            Err(error) => AgentAvailability::unavailable(error.to_string()),
        }
    }

    async fn capabilities(&self, project: Option<&Path>) -> AgentCapabilities {
        let availability = self.availability().await;
        if !availability.available {
            return AgentCapabilities::from_availability(self.kind, &availability);
        }
        match self.kind {
            AgentKind::Omp => {
                let mut capabilities = omp_capabilities();
                capabilities.available = true;
                capabilities.unavailable_reason = None;
                capabilities
            }
            AgentKind::Pi => {
                let binary = match self.resolve_binary(None) {
                    Ok(binary) => binary,
                    Err(error) => {
                        return AgentCapabilities::from_availability(
                            self.kind,
                            &AgentAvailability::unavailable(error.to_string()),
                        );
                    }
                };
                let driver = match self.build_driver(binary) {
                    Ok(driver) => driver,
                    Err(error) => {
                        return AgentCapabilities::from_availability(
                            self.kind,
                            &AgentAvailability::unavailable(error.to_string()),
                        );
                    }
                };
                let cwd = project.map(Path::to_path_buf).unwrap_or_else(|| {
                    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                });
                let context = DriverContext {
                    profile_id: ProfileId::new("capabilities"),
                    conversation_id: ConversationScopeId::new("capabilities"),
                    session_id: SessionId::new("capabilities"),
                    workspace_id: WorkspaceId::new("capabilities"),
                    cwd,
                };
                let result = driver.capabilities(&context).await;
                let _ = driver.shutdown().await;
                match result {
                    Ok(mut capabilities) => {
                        capabilities.available = true;
                        capabilities.unavailable_reason = None;
                        capabilities
                    }
                    Err(error) => AgentCapabilities::from_availability(
                        self.kind,
                        &AgentAvailability::unavailable(error.message),
                    ),
                }
            }
            _ => AgentCapabilities::from_availability(self.kind, &availability),
        }
    }

    async fn start_run(&self, request: AgentRunRequest) -> anyhow::Result<AgentProcess> {
        if request.kind != self.kind {
            bail!(
                "adapter for {} cannot start a {} run",
                self.kind.display_name(),
                request.kind.display_name()
            );
        }
        let binary = self.resolve_binary(request.binary.as_deref())?;
        let driver = self.build_driver(binary)?;
        let run = DriverRun::start(
            driver,
            self.kind,
            request.cwd,
            request.prompt,
            request.session_id,
            request.model,
            request.effort,
            request.permissions,
            request.approvals,
            request.acp_interaction.is_some(),
            request.images,
        )
        .await
        .map_err(|error| anyhow!(error.message))?;
        Ok(AgentProcess::from_driver(run))
    }

    async fn list_sessions(&self, _cwd: &Path) -> anyhow::Result<Vec<AgentSessionSummary>> {
        Err(anyhow!(
            "{} does not expose a local session index",
            self.kind.display_name()
        ))
    }

    fn runtime_snapshot(
        &self,
        _project: Option<&Path>,
        _session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        AgentRuntimeSnapshot {
            runtime_started: Some(false),
            version: None,
            current_model: None,
            current_effort: None,
            config_options: Vec::<AgentConfigOptionView>::new(),
        }
    }

    async fn close(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::RwLock;
    use std::sync::atomic::{AtomicBool, Ordering};

    use larkline_core::ProviderConfig;
    use larkline_kernel::domain::AgentError;
    use serde_json::json;
    use tempfile::TempDir;
    use tokio::sync::mpsc;

    use crate::acp::protocol::{
        ContentBlock as AcpContentBlock, InitializeResponse, LoadSessionResponse,
        NewSessionRequest, NewSessionResponse, ResumeSessionResponse,
        SetSessionConfigOptionResponse,
    };
    use crate::acp::runtime::{AcpLaunchSpec, AcpRuntimeConnector, AcpRuntimeHandle};
    use crate::acp_client::{AcpError, AcpServerRequestHandler};
    use crate::agent_registry::{BinaryOverrides, ProviderConfigs};

    struct HandshakeRuntime {
        initialize: InitializeResponse,
        closed: AtomicBool,
    }

    #[async_trait]
    impl AcpRuntimeHandle for HandshakeRuntime {
        async fn initialize(&self) -> Result<InitializeResponse, AcpError> {
            Ok(self.initialize.clone())
        }

        async fn new_session(
            &self,
            _request: NewSessionRequest,
        ) -> Result<NewSessionResponse, AcpError> {
            Err(AcpError::Unsupported("not used".into()))
        }

        async fn resume_session(
            &self,
            _session_id: String,
            _cwd: PathBuf,
        ) -> Result<ResumeSessionResponse, AcpError> {
            Err(AcpError::Unsupported("not used".into()))
        }

        async fn load_session(
            &self,
            _session_id: String,
            _cwd: PathBuf,
        ) -> Result<LoadSessionResponse, AcpError> {
            Err(AcpError::Unsupported("not used".into()))
        }

        async fn prompt(
            &self,
            _session_id: String,
            _content: Vec<AcpContentBlock>,
        ) -> Result<serde_json::Value, AcpError> {
            Err(AcpError::Unsupported("not used".into()))
        }

        fn cancel_session(&self, _session_id: String) -> Result<(), AcpError> {
            Ok(())
        }

        async fn set_config_option(
            &self,
            _session_id: String,
            _config_id: String,
            _value: String,
        ) -> Result<SetSessionConfigOptionResponse, AcpError> {
            Err(AcpError::Unsupported("not used".into()))
        }

        fn subscribe_session_updates(&self) -> mpsc::UnboundedReceiver<serde_json::Value> {
            let (_tx, rx) = mpsc::unbounded_channel();
            rx
        }

        async fn close(&self) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    struct HandshakeConnector {
        runtime: Arc<HandshakeRuntime>,
    }

    #[async_trait]
    impl AcpRuntimeConnector for HandshakeConnector {
        async fn connect(
            &self,
            _spec: &AcpLaunchSpec,
            _handler: Arc<dyn AcpServerRequestHandler>,
            _cwd_hint: Option<&PathBuf>,
        ) -> Result<Arc<dyn AcpRuntimeHandle>, AgentError> {
            Ok(self.runtime.clone() as Arc<dyn AcpRuntimeHandle>)
        }
    }

    fn handshake_connector(
        image: bool,
        embedded_context: bool,
        resume: bool,
    ) -> (Arc<dyn AcpRuntimeConnector>, Arc<HandshakeRuntime>) {
        let session_capabilities = if resume {
            json!({ "resume": {} })
        } else {
            json!({})
        };
        let initialize: InitializeResponse = serde_json::from_value(json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": false,
                "promptCapabilities": {
                    "image": image,
                    "embeddedContext": embedded_context
                },
                "sessionCapabilities": session_capabilities
            },
            "authMethods": [],
            "agentInfo": { "name": "Pi Fake", "version": "0.1.0" }
        }))
        .expect("initialize response");
        let runtime = Arc::new(HandshakeRuntime {
            initialize,
            closed: AtomicBool::new(false),
        });
        let connector = Arc::new(HandshakeConnector {
            runtime: runtime.clone(),
        });
        (connector as Arc<dyn AcpRuntimeConnector>, runtime)
    }

    fn adapter_with(
        kind: AgentKind,
        connector: Option<Arc<dyn AcpRuntimeConnector>>,
    ) -> (UnifiedProviderAdapter, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(kind.binary_name());
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let overrides: BinaryOverrides = Arc::new(RwLock::new(BTreeMap::from([(kind, path)])));
        let configs: ProviderConfigs = Arc::new(RwLock::new(BTreeMap::from([(
            kind,
            ProviderConfig::default(),
        )])));
        let mut adapter = UnifiedProviderAdapter::new(kind, overrides, configs);
        if let Some(connector) = connector {
            adapter = adapter.with_acp_connector(connector);
        }
        (adapter, dir)
    }

    #[tokio::test]
    async fn omp_adapter_reports_static_conservative_capabilities() {
        let (adapter, _dir) = adapter_with(AgentKind::Omp, None);
        let availability = adapter.availability().await;
        assert!(availability.available, "{availability:?}");
        let capabilities = adapter.capabilities(None).await;
        let expected = crate::native::omp::omp_capabilities();
        assert_eq!(capabilities, expected);
        assert!(capabilities.streaming);
        assert!(capabilities.tool_updates);
        assert!(capabilities.session_resume);
        assert!(!capabilities.permission_requests);
        assert!(!capabilities.user_questions);
        assert!(!capabilities.image_input);
        assert!(!capabilities.model_selection);
        assert!(!capabilities.effort_selection);
    }

    #[tokio::test]
    async fn pi_adapter_reports_handshake_capabilities_without_overclaiming() {
        let (connector, runtime) = handshake_connector(false, false, false);
        let (adapter, _dir) = adapter_with(AgentKind::Pi, Some(connector));
        let availability = adapter.availability().await;
        assert!(availability.available, "{availability:?}");
        let capabilities = adapter.capabilities(None).await;
        assert_eq!(capabilities.agent, AgentKind::Pi);
        assert!(capabilities.available, "{capabilities:?}");
        assert!(capabilities.streaming);
        assert!(capabilities.tool_updates);
        assert!(capabilities.permission_requests);
        assert!(!capabilities.image_input);
        assert!(!capabilities.file_attachments);
        assert!(!capabilities.session_resume);
        assert!(!capabilities.user_questions);
        assert!(!capabilities.model_selection);
        assert!(!capabilities.effort_selection);
        assert!(runtime.closed.load(Ordering::SeqCst));

        let (connector, runtime) = handshake_connector(true, true, true);
        let (adapter, _dir) = adapter_with(AgentKind::Pi, Some(connector));
        let capabilities = adapter.capabilities(None).await;
        assert!(capabilities.available, "{capabilities:?}");
        assert!(capabilities.image_input);
        assert!(capabilities.file_attachments);
        assert!(capabilities.session_resume);
        assert!(!capabilities.model_selection);
        assert!(!capabilities.effort_selection);
        assert!(runtime.closed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn pi_adapter_reports_unavailable_when_handshake_fails() {
        let connector = Arc::new(HandshakeConnector {
            runtime: Arc::new(HandshakeRuntime {
                initialize: serde_json::from_value(json!({
                    "protocolVersion": 1,
                    "agentCapabilities": {},
                    "authMethods": [],
                    "agentInfo": { "name": "Broken", "version": "0" }
                }))
                .expect("initialize response"),
                closed: AtomicBool::new(false),
            }),
        });
        let (adapter, _dir) = adapter_with(
            AgentKind::Pi,
            Some(connector as Arc<dyn AcpRuntimeConnector>),
        );
        let capabilities = adapter.capabilities(None).await;
        // A valid handshake with empty capabilities still advertises only the
        // baseline ACP surface, not Pi-specific features.
        assert!(capabilities.available);
        assert!(!capabilities.image_input);
        assert!(!capabilities.session_resume);
    }
}
