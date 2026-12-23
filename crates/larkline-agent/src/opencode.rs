//! OpenCode ACP adapter.
//!
//! One `OpenCodeAdapter` per bridge lazily starts a shared `opencode acp`
//! child process through the official `agent-client-protocol` SDK wrapper in
//! `acp_client.rs`. Sessions live in that shared process; each larkline run
//! gets its own translated event queue and cancel handle. Nothing here starts
//! a long-lived process on capability/availability probes.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::Duration;

use crate::acp::{
    AcpTranslator, ConfigOption, InitializeResponseExt, SessionInfoExt, format_acp_error,
    image_block, session_update_kind, text_block,
};
use crate::{
    AgentEvent, BridgePromptContext, PermissionResponse, QuestionAnswer, TerminationReason,
    build_bridge_system_prompt,
};
use agent_client_protocol::v1::schema::{
    CreateElicitationRequest, ElicitationAction, ElicitationMode, ElicitationScope,
    InitializeResponse, PromptResponse, RequestPermissionOutcome, RequestPermissionRequest,
};
use anyhow::{anyhow, bail};
use async_trait::async_trait;
use larkline_core::AgentKind;
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tokio::task::JoinHandle;

use crate::acp_client::{
    AcpError, AcpExitInfo, AcpRuntime, AcpServerRequestHandler, AcpSpawnOptions,
    prompt_response_value,
};
use crate::acp_interaction::{
    AcpRunInteraction, PermissionPolicyDecision, elicitation_request_from_sdk,
    permission_request_from_sdk, policy_outcome, sdk_elicitation_outcome, sdk_permission_outcome,
    select_permission_decision, tool_call_title, tool_kind_label,
};
#[cfg(test)]
use crate::acp_interaction::{ElicitationRequest, PermissionRequest};
use crate::agent_registry::{
    AgentAdapter, AgentAvailability, AgentCapabilities, AgentConfigOptionView, AgentOption,
    AgentRunRequest, AgentRuntimeSnapshot, AgentSessionSummary, BinaryOverrides, ProviderConfigs,
    resolve_binary,
};
use crate::agent_runner::AgentProcess;
use crate::agent_settings::default_option;
use larkline_core::domain::permission::AccessMode;

/// Default grace for `session/cancel` before dropping the prompt request
/// future (which sends `$/cancel_request` through the SDK).
pub const DEFAULT_CANCEL_GRACE: Duration = Duration::from_secs(5);
/// Short-lived preflight probe timeout (`--version` / `acp --help`).
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Factory abstraction so tests can inject an in-process SDK transport instead
/// of spawning `opencode acp`.
#[async_trait]
pub(crate) trait OpenCodeRuntimeFactory: Send + Sync {
    async fn start(
        &self,
        options: AcpSpawnOptions,
        handler: Arc<dyn AcpServerRequestHandler>,
    ) -> Result<AcpRuntime, AcpError>;
}

struct SpawnRuntimeFactory;

#[async_trait]
impl OpenCodeRuntimeFactory for SpawnRuntimeFactory {
    async fn start(
        &self,
        options: AcpSpawnOptions,
        handler: Arc<dyn AcpServerRequestHandler>,
    ) -> Result<AcpRuntime, AcpError> {
        AcpRuntime::start(options, handler).await
    }
}

struct RuntimeSlot {
    id: u64,
    runtime: Arc<AcpRuntime>,
}

#[derive(Debug, Clone, Default)]
struct SessionCache {
    cwd: Option<PathBuf>,
    config_options: Vec<ConfigOption>,
    commands: Vec<Value>,
    title: Option<String>,
}

struct AdapterInner {
    overrides: BinaryOverrides,
    provider_configs: ProviderConfigs,
    factory: Arc<dyn OpenCodeRuntimeFactory>,
    cancel_grace: Duration,
    runtime: AsyncMutex<Option<RuntimeSlot>>,
    next_runtime_id: AtomicU64,
    next_run_id: AtomicU64,
    loaded_sessions: StdMutex<HashMap<String, PathBuf>>,
    /// Active prompt guard: session id -> run id.
    active_prompts: StdMutex<HashMap<String, u64>>,
    /// Last observed configOptions per project/cwd for `capabilities(project)`.
    project_configs: StdMutex<HashMap<PathBuf, Vec<ConfigOption>>>,
    /// Per-session options/commands/title cache.
    sessions: StdMutex<HashMap<String, SessionCache>>,
    /// Last observed `opencode --version` line from availability probes.
    binary_version: StdMutex<Option<String>>,
    /// Active run interaction routing per session (headless or IM broker).
    active_interactions: StdMutex<HashMap<String, ActiveInteraction>>,
    /// Sequence for adapter-generated ACP interaction request ids.
    next_interaction_id: AtomicU64,
}

#[derive(Clone)]
struct ActiveInteraction {
    runtime_id: u64,
    run_id: u64,
    access: AccessMode,
    cwd: PathBuf,
    interaction: Option<AcpRunInteraction>,
    event_tx: mpsc::UnboundedSender<Vec<AgentEvent>>,
}

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl AdapterInner {
    fn clear_loaded_and_active(&self) {
        lock(&self.loaded_sessions).clear();
        lock(&self.active_prompts).clear();
    }

    fn clear_caches(&self) {
        lock(&self.project_configs).clear();
        lock(&self.sessions).clear();
    }

    fn mark_session_loaded(&self, session_id: &str, cwd: &Path) {
        lock(&self.loaded_sessions).insert(session_id.to_string(), cwd.to_path_buf());
    }

    fn loaded_session_cwd(&self, session_id: &str) -> Option<PathBuf> {
        lock(&self.loaded_sessions).get(session_id).cloned()
    }

    fn reserve_active(&self, session_id: &str, run_id: u64) -> bool {
        let mut active = lock(&self.active_prompts);
        if active.contains_key(session_id) {
            return false;
        }
        active.insert(session_id.to_string(), run_id);
        true
    }

    fn release_active(&self, session_id: &str, run_id: u64) {
        let mut active = lock(&self.active_prompts);
        if active
            .get(session_id)
            .is_some_and(|active_run| *active_run == run_id)
        {
            active.remove(session_id);
        }
    }

    fn register_interaction(&self, session_id: &str, entry: ActiveInteraction) {
        lock(&self.active_interactions).insert(session_id.to_string(), entry);
    }

    fn interaction_dispatch(&self, session_id: &str) -> Option<ActiveInteraction> {
        lock(&self.active_interactions).get(session_id).cloned()
    }

    async fn cancel_interactions_for_session(&self, session_id: &str, run_id: u64) {
        let interaction = {
            let mut active = lock(&self.active_interactions);
            if active
                .get(session_id)
                .is_some_and(|entry| entry.run_id == run_id)
            {
                active
                    .remove(session_id)
                    .and_then(|entry| entry.interaction)
            } else {
                None
            }
        };
        if let Some(AcpRunInteraction { ctx, handler }) = interaction {
            handler.cancel_run(&ctx).await;
        }
    }

    async fn cancel_interactions_for_runtime(&self, runtime_id: u64) {
        let interactions: Vec<AcpRunInteraction> = {
            let mut active = lock(&self.active_interactions);
            let keys: Vec<String> = active
                .iter()
                .filter(|(_, entry)| entry.runtime_id == runtime_id)
                .map(|(session_id, _)| session_id.clone())
                .collect();
            keys.into_iter()
                .filter_map(|key| active.remove(&key))
                .filter_map(|entry| entry.interaction)
                .collect()
        };
        for AcpRunInteraction { ctx, handler } in interactions {
            handler.cancel_run(&ctx).await;
        }
    }

    async fn cancel_all_interactions(&self) {
        let interactions: Vec<AcpRunInteraction> = {
            let mut active = lock(&self.active_interactions);
            active
                .drain()
                .filter_map(|(_, entry)| entry.interaction)
                .collect()
        };
        for AcpRunInteraction { ctx, handler } in interactions {
            handler.cancel_run(&ctx).await;
        }
    }

    fn session_config_options(&self, session_id: &str) -> Vec<ConfigOption> {
        lock(&self.sessions)
            .get(session_id)
            .map(|cache| cache.config_options.clone())
            .unwrap_or_default()
    }

    fn project_config_options(&self, project: &Path) -> Vec<ConfigOption> {
        let cached = lock(&self.project_configs).get(project).cloned();
        if cached.as_ref().is_some_and(|options| !options.is_empty()) {
            return cached.unwrap_or_default();
        }
        let canonical = std::fs::canonicalize(project).ok();
        if let Some(canonical) = canonical.as_deref().filter(|path| *path != project) {
            let cached = lock(&self.project_configs).get(canonical).cloned();
            if cached.as_ref().is_some_and(|options| !options.is_empty()) {
                return cached.unwrap_or_default();
            }
        }
        let keys: Vec<PathBuf> = std::iter::once(project.to_path_buf())
            .chain(canonical)
            .collect();
        lock(&self.sessions)
            .values()
            .find(|cache| {
                cache.cwd.as_ref().is_some_and(|cwd| keys.contains(cwd))
                    && cache
                        .config_options
                        .iter()
                        .any(|option| option_is_model(option) || option_is_effort(option))
            })
            .map(|cache| cache.config_options.clone())
            .unwrap_or_default()
    }

    fn record_session_options(&self, session_id: &str, cwd: &Path, options: &[ConfigOption]) {
        {
            let mut sessions = lock(&self.sessions);
            let entry = sessions.entry(session_id.to_string()).or_default();
            entry.cwd = Some(cwd.to_path_buf());
            entry.config_options = options.to_vec();
        }
        if !options.is_empty() {
            let mut projects = lock(&self.project_configs);
            let changed = projects
                .get(cwd)
                .is_none_or(|cached| cached.as_slice() != options);
            if changed {
                projects.insert(cwd.to_path_buf(), options.to_vec());
            }
        }
    }

    fn session_title(&self, session_id: &str) -> Option<String> {
        lock(&self.sessions)
            .get(session_id)
            .and_then(|cache| cache.title.clone())
    }

    fn observe_live_state(&self, session_id: &str, cwd: &Path, translator: &AcpTranslator) {
        let options = translator.config_options();
        let commands = translator.available_commands();
        let title = translator.title();
        {
            let mut sessions = lock(&self.sessions);
            let entry = sessions.entry(session_id.to_string()).or_default();
            entry.cwd = Some(cwd.to_path_buf());
            if entry.config_options.as_slice() != options {
                entry.config_options = options.to_vec();
            }
            if entry.commands.as_slice() != commands {
                entry.commands = commands.to_vec();
            }
            if entry.title.as_deref() != title {
                entry.title = title.map(str::to_string);
            }
        }
        if !options.is_empty() {
            let mut projects = lock(&self.project_configs);
            let changed = projects
                .get(cwd)
                .is_none_or(|cached| cached.as_slice() != options);
            if changed {
                projects.insert(cwd.to_path_buf(), options.to_vec());
            }
        }
    }

    async fn finish_run(
        &self,
        session_id: &str,
        run_id: u64,
        cwd: &Path,
        translator: &AcpTranslator,
    ) {
        self.observe_live_state(session_id, cwd, translator);
        self.release_active(session_id, run_id);
        self.cancel_interactions_for_session(session_id, run_id)
            .await;
    }

    async fn ensure_runtime(
        self: &Arc<Self>,
        cwd: &Path,
        request_binary: Option<&Path>,
    ) -> anyhow::Result<(u64, Arc<AcpRuntime>, InitializeResponse)> {
        let binary = resolve_binary(AgentKind::Opencode, request_binary, &self.overrides)
            .map_err(|err| {
                anyhow!(
                    "{err}。请安装 OpenCode 并确认 `opencode --version` / `opencode acp --help` 可用，或通过 OPENCODE_BIN / agents.binaries.opencode 指定二进制路径"
                )
            })?;
        let mut guard = self.runtime.lock().await;
        if let Some(slot) = guard.as_ref()
            && slot.runtime.is_alive()
            && let Some(init) = slot.runtime.initialize_response()
        {
            return Ok((slot.id, slot.runtime.clone(), init));
        }
        if let Some(dead) = guard.take() {
            tracing::warn!(
                runtime_id = dead.id,
                "OpenCode ACP runtime is not alive; starting a fresh process"
            );
            self.clear_loaded_and_active();
            // Cancel interactions owned by the dead runtime here, before a
            // replacement starts: the old exit watcher may later observe an id
            // mismatch because the slot has already been replaced.
            self.cancel_interactions_for_runtime(dead.id).await;
        }

        let config = self
            .provider_configs
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&AgentKind::Opencode)
            .cloned();
        if let Some(config) = config.as_ref()
            && let Some(raw) = config.transport.as_deref()
        {
            let transport = larkline_core::domain::runtime::AgentTransport::parse(raw)
                .ok_or_else(|| anyhow!("invalid OpenCode transport `{raw}`"))?;
            if transport != larkline_core::domain::runtime::AgentTransport::AcpStdio {
                bail!(
                    "OpenCode transport `{}` is not supported by the legacy ACP adapter",
                    transport.as_str()
                );
            }
        }
        let mut options = AcpSpawnOptions::new(binary.clone()).cwd(cwd.to_path_buf());
        if let Some(args) = config.as_ref().and_then(|config| config.args.clone()) {
            options = options.args(args);
        }
        // The shared runtime uses one router handler; each active session
        // resolves its own per-run interaction handler/context (or headless
        // policy decision) at request time.
        let handler: Arc<dyn AcpServerRequestHandler> = Arc::new(AdapterInteractionRouter {
            inner: Arc::downgrade(self),
        });
        let runtime = Arc::new(
            self.factory
                .start(options, handler)
                .await
                .map_err(|err| startup_error(&binary, err))?,
        );
        let init = runtime
            .initialize_response()
            .ok_or_else(|| anyhow!("OpenCode ACP 已启动但缺少 initialize 响应"))?;
        let id = self.next_runtime_id.fetch_add(1, Ordering::SeqCst) + 1;
        *guard = Some(RuntimeSlot {
            id,
            runtime: runtime.clone(),
        });
        self.clear_loaded_and_active();
        drop(guard);

        let exit_rx = runtime.subscribe_exit();
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut rx = exit_rx;
            loop {
                let current = rx.borrow().clone();
                if let Some(info) = current {
                    on_runtime_exit(weak, id, info).await;
                    return;
                }
                if rx.changed().await.is_err() {
                    let current = rx.borrow().clone();
                    let info = current.unwrap_or_else(|| {
                        AcpExitInfo::new("ACP connection closed without exit info", "")
                    });
                    on_runtime_exit(weak, id, info).await;
                    return;
                }
            }
        });
        Ok((id, runtime, init))
    }
}

async fn on_runtime_exit(weak: std::sync::Weak<AdapterInner>, id: u64, info: AcpExitInfo) {
    let Some(inner) = weak.upgrade() else {
        return;
    };
    let matched = {
        let mut guard = inner.runtime.lock().await;
        if guard.as_ref().is_some_and(|slot| slot.id == id) {
            *guard = None;
            inner.clear_loaded_and_active();
            true
        } else {
            false
        }
    };
    inner.cancel_interactions_for_runtime(id).await;
    if matched {
        tracing::warn!(
            runtime_id = id,
            exit = %info,
            "OpenCode ACP runtime exited; state cleared for lazy restart"
        );
    } else {
        tracing::info!(
            runtime_id = id,
            exit = %info,
            "stale ACP runtime exit observed after replacement; cleaned its pending interactions"
        );
    }
}

/// Adapter for OpenCode's ACP server (`opencode acp`).
pub struct OpenCodeAdapter {
    inner: Arc<AdapterInner>,
}

impl Default for OpenCodeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenCodeAdapter {
    /// Create an adapter with its own (empty) binary override table.
    pub fn new() -> Self {
        let overrides: BinaryOverrides = Arc::new(RwLock::new(BTreeMap::new()));
        Self::with_overrides(overrides)
    }

    /// Create an adapter sharing the registry's binary override table.
    pub(crate) fn with_overrides(overrides: BinaryOverrides) -> Self {
        Self::with_overrides_and_config(overrides, Arc::new(RwLock::new(BTreeMap::new())))
    }

    pub(crate) fn with_overrides_and_config(
        overrides: BinaryOverrides,
        provider_configs: ProviderConfigs,
    ) -> Self {
        Self::with_parts_and_config(
            overrides,
            provider_configs,
            Arc::new(SpawnRuntimeFactory),
            DEFAULT_CANCEL_GRACE,
        )
    }

    #[cfg(test)]
    fn with_parts(
        overrides: BinaryOverrides,
        factory: Arc<dyn OpenCodeRuntimeFactory>,
        cancel_grace: Duration,
    ) -> Self {
        Self::with_parts_and_config(
            overrides,
            Arc::new(RwLock::new(BTreeMap::new())),
            factory,
            cancel_grace,
        )
    }

    fn with_parts_and_config(
        overrides: BinaryOverrides,
        provider_configs: ProviderConfigs,
        factory: Arc<dyn OpenCodeRuntimeFactory>,
        cancel_grace: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(AdapterInner {
                overrides,
                provider_configs,
                factory,
                cancel_grace,
                runtime: AsyncMutex::new(None),
                next_runtime_id: AtomicU64::new(0),
                next_run_id: AtomicU64::new(0),
                loaded_sessions: StdMutex::new(HashMap::new()),
                active_prompts: StdMutex::new(HashMap::new()),
                project_configs: StdMutex::new(HashMap::new()),
                sessions: StdMutex::new(HashMap::new()),
                binary_version: StdMutex::new(None),
                active_interactions: StdMutex::new(HashMap::new()),
                next_interaction_id: AtomicU64::new(0),
            }),
        }
    }

    async fn check_availability(&self) -> AgentAvailability {
        let binary = match resolve_binary(AgentKind::Opencode, None, &self.inner.overrides) {
            Ok(binary) => binary,
            Err(err) => return AgentAvailability::unavailable(err.to_string()),
        };
        match run_probe(&binary, &["--version"], PROBE_TIMEOUT).await {
            Ok(output) => {
                let version = output
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(|line| line.chars().take(200).collect::<String>());
                *lock(&self.inner.binary_version) = version;
            }
            Err(message) => {
                *lock(&self.inner.binary_version) = None;
                return AgentAvailability::unavailable(format!(
                    "OpenCode binary {} `--version` failed: {message}; 请确认已安装 OpenCode 或通过 OPENCODE_BIN / agents.binaries.opencode 指定正确路径",
                    binary.display()
                ));
            }
        }
        if let Err(message) = run_probe(&binary, &["acp", "--help"], PROBE_TIMEOUT).await {
            *lock(&self.inner.binary_version) = None;
            return AgentAvailability::unavailable(format!(
                "OpenCode binary {} `acp --help` failed (OpenCode ACP unsupported): {message}; 请升级 OpenCode 到支持 ACP 的版本",
                binary.display()
            ));
        }
        AgentAvailability::available(binary)
    }

    async fn capabilities_for(&self, project: Option<&Path>) -> AgentCapabilities {
        let availability = self.check_availability().await;
        let mut capabilities =
            AgentCapabilities::from_availability(AgentKind::Opencode, &availability);
        let options = project
            .map(|path| self.inner.project_config_options(path))
            .unwrap_or_default();
        if !options.is_empty() {
            let (models, efforts) = model_effort_options(&options);
            if models.len() > 1 {
                capabilities.models = models;
            }
            if efforts.len() > 1 {
                capabilities.efforts = efforts;
            }
        }
        capabilities
    }

    async fn start_opencode_run(&self, request: AgentRunRequest) -> anyhow::Result<AgentProcess> {
        if request.kind != AgentKind::Opencode {
            bail!(
                "adapter for {} cannot start a {} run",
                AgentKind::Opencode.display_name(),
                request.kind.display_name()
            );
        }
        let inner = Arc::clone(&self.inner);
        let (runtime_id, runtime, init) = inner
            .ensure_runtime(&request.cwd, request.binary.as_deref())
            .await?;
        let cwd = request.cwd.clone();
        let run_id = inner.next_run_id.fetch_add(1, Ordering::SeqCst) + 1;
        let (session_id, mut config_options, active_guard) = match request
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(existing) => {
                let session_id = existing.to_string();
                let guard = ActiveGuard::reserve(Arc::clone(&inner), &session_id, run_id)
                    .ok_or_else(|| {
                        anyhow!(
                            "OpenCode 会话 {session_id} 已有正在运行的 prompt，请等待完成或先停止当前运行"
                        )
                    })?;
                match inner.loaded_session_cwd(&session_id) {
                    Some(loaded_cwd) if loaded_cwd == cwd => {
                        let options = inner.session_config_options(&session_id);
                        (session_id, options, guard)
                    }
                    Some(loaded_cwd) => {
                        bail!(
                            "OpenCode 会话 {session_id} 已加载于目录 {}，不能在目录 {} 复用；请切回原目录或使用 /new 新建会话",
                            loaded_cwd.display(),
                            cwd.display()
                        )
                    }
                    None => {
                        let options = if init.supports_resume() {
                            match runtime
                                .resume_session_for(session_id.clone(), cwd.clone())
                                .await
                            {
                                Ok(response) => parse_session_config_options(&response),
                                Err(resume_err) if init.supports_load_session() => {
                                    tracing::warn!(
                                        session_id = %session_id,
                                        error = %acp_error_message(&resume_err),
                                        "OpenCode session/resume failed; trying session/load"
                                    );
                                    let response = runtime
                                        .load_session_for(session_id.clone(), cwd.clone())
                                        .await
                                        .map_err(|load_err| {
                                            session_restore_fallback_error(
                                                &session_id,
                                                &resume_err,
                                                &load_err,
                                            )
                                        })?;
                                    parse_session_config_options(&response)
                                }
                                Err(err) => {
                                    return Err(session_restore_error(
                                        &session_id,
                                        "session/resume",
                                        &err,
                                    ));
                                }
                            }
                        } else if init.supports_load_session() {
                            let response = runtime
                                .load_session_for(session_id.clone(), cwd.clone())
                                .await
                                .map_err(|err| {
                                    session_restore_error(&session_id, "session/load", &err)
                                })?;
                            parse_session_config_options(&response)
                        } else {
                            bail!(
                                "OpenCode 会话 {session_id} 无法恢复：当前 ACP agent 未声明 session resume/load 能力，请使用 /new 新建会话"
                            );
                        };
                        inner.mark_session_loaded(&session_id, &cwd);
                        inner.record_session_options(&session_id, &cwd, &options);
                        (session_id, options, guard)
                    }
                }
            }
            None => {
                let response = runtime
                    .new_session_cwd(cwd.clone())
                    .await
                    .map_err(|err| session_new_error(&err))?;
                let session_id = response.session_id.0.to_string();
                let options = parse_session_config_options(&response);
                let guard = ActiveGuard::reserve(Arc::clone(&inner), &session_id, run_id)
                    .ok_or_else(|| anyhow!("OpenCode 新会话 {session_id} 已在运行中"))?;
                inner.mark_session_loaded(&session_id, &cwd);
                inner.record_session_options(&session_id, &cwd, &options);
                (session_id, options, guard)
            }
        };

        let mut config_notices = Vec::new();
        if let Some(model) = request
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let (updated, notice) = apply_config_choice(
                &runtime,
                &session_id,
                &config_options,
                ConfigTarget::Model,
                model,
            )
            .await?;
            config_options = updated;
            if let Some(notice) = notice {
                config_notices.push(notice);
            }
            inner.record_session_options(&session_id, &cwd, &config_options);
        }
        if let Some(effort) = request
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let (updated, notice) = apply_config_choice(
                &runtime,
                &session_id,
                &config_options,
                ConfigTarget::Effort,
                effort,
            )
            .await?;
            config_options = updated;
            if let Some(notice) = notice {
                config_notices.push(notice);
            }
            inner.record_session_options(&session_id, &cwd, &config_options);
        }

        let blocks = build_prompt_blocks(&request, init.supports_image());
        let mut translator = AcpTranslator::for_session(session_id.clone());
        translator.set_config_options(config_options);

        let (event_tx, event_rx) = mpsc::unbounded_channel::<Vec<AgentEvent>>();
        let (result_tx, result_rx) = mpsc::unbounded_channel::<Result<PromptResponse, AcpError>>();
        let (escalate_tx, escalate_rx) = mpsc::unbounded_channel::<()>();
        let (done_tx, _done_rx) = watch::channel(false);
        let control = Arc::new(RunControl {
            inner: Arc::clone(&inner),
            session_id: session_id.clone(),
            run_id,
            runtime: runtime.clone(),
            prompt_task: StdMutex::new(None),
            escalate_tx,
            prompt_aborted: AtomicBool::new(false),
            prompt_started: AtomicBool::new(false),
            done: done_tx,
            cancel_grace: inner.cancel_grace,
        });

        inner.register_interaction(
            &session_id,
            ActiveInteraction {
                runtime_id,
                run_id,
                access: request.permissions.effective_access(),
                cwd: cwd.clone(),
                interaction: request.acp_interaction.clone(),
                event_tx: event_tx.clone(),
            },
        );

        // Subscribe before sending session/prompt so no update can be missed.
        let updates_rx = runtime.subscribe_session_updates();
        let prompt_handle = tokio::spawn({
            let runtime = runtime.clone();
            let session = session_id.clone();
            let blocks = blocks.clone();
            let prompt_control = Arc::clone(&control);
            async move {
                prompt_control.prompt_started.store(true, Ordering::SeqCst);
                let result = runtime.session_prompt(session, blocks).await;
                let _ = result_tx.send(result);
            }
        });
        *lock(&control.prompt_task) = Some(prompt_handle);

        let mut initial = vec![AgentEvent::System {
            session_id: Some(session_id.clone()),
            thread_id: None,
            cwd: Some(cwd.to_string_lossy().into_owned()),
            model: request.model.clone(),
        }];
        initial.extend(
            config_notices
                .into_iter()
                .map(|message| AgentEvent::Notice { message }),
        );
        let actor = RunActor {
            inner: Arc::clone(&inner),
            control: Arc::clone(&control),
            runtime,
            session_id,
            cwd,
            translator,
            event_tx,
            updates_rx,
            result_rx,
            escalate_rx,
            initial,
        };
        tokio::spawn(actor.run());
        active_guard.commit();
        Ok(AgentProcess::from_acp(AcpRun {
            events: event_rx,
            control,
        }))
    }

    async fn apply_session_config_on_adapter(
        &self,
        session_id: &str,
        cwd: &Path,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> anyhow::Result<()> {
        let runtime = {
            let guard = self.inner.runtime.lock().await;
            match guard.as_ref() {
                Some(slot)
                    if slot.runtime.is_alive()
                        && self.inner.loaded_session_cwd(session_id).as_deref() == Some(cwd) =>
                {
                    Some(slot.runtime.clone())
                }
                _ => None,
            }
        };
        let Some(runtime) = runtime else {
            return Ok(());
        };
        let mut options = self.inner.session_config_options(session_id);
        if let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) {
            let (updated, notice) =
                apply_config_choice(&runtime, session_id, &options, ConfigTarget::Model, model)
                    .await?;
            options = updated;
            if let Some(notice) = notice {
                tracing::warn!(session_id, notice = %notice, "OpenCode model fallback");
            }
        }
        if let Some(effort) = effort.map(str::trim).filter(|value| !value.is_empty()) {
            let (updated, notice) =
                apply_config_choice(&runtime, session_id, &options, ConfigTarget::Effort, effort)
                    .await?;
            options = updated;
            if let Some(notice) = notice {
                tracing::warn!(session_id, notice = %notice, "OpenCode effort fallback");
            }
        }
        self.inner.record_session_options(session_id, cwd, &options);
        Ok(())
    }

    /// Best-effort snapshot for `/status` and `/doctor`. Reads only cached
    /// state; it never starts or probes the ACP runtime.
    pub fn runtime_snapshot_on_adapter(
        &self,
        project: Option<&Path>,
        session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        let options = session_id
            .map(|id| self.inner.session_config_options(id))
            .filter(|options| !options.is_empty())
            .or_else(|| {
                project
                    .map(|path| self.inner.project_config_options(path))
                    .filter(|options| !options.is_empty())
            })
            .unwrap_or_default();
        let current_model = options
            .iter()
            .find(|option| option_is_model(option))
            .and_then(|option| option.current_string())
            .map(str::to_string);
        let current_effort = options
            .iter()
            .find(|option| !option_is_model(option) && option_is_effort(option))
            .and_then(|option| option.current_string())
            .map(str::to_string);
        let config_options = options
            .iter()
            .map(|option| AgentConfigOptionView {
                id: option.id.clone(),
                name: if option.name.trim().is_empty() {
                    option.id.clone()
                } else {
                    option.name.clone()
                },
                current: option.current_value.as_ref().map(|value| match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                }),
            })
            .collect();
        let runtime_started = match self.inner.runtime.try_lock() {
            Ok(slot) => Some(slot.as_ref().is_some_and(|slot| slot.runtime.is_alive())),
            Err(_) => Some(true),
        };
        let version = lock(&self.inner.binary_version).clone();
        AgentRuntimeSnapshot {
            runtime_started,
            version,
            current_model,
            current_effort,
            config_options,
        }
    }

    /// List OpenCode sessions for `cwd` via ACP `session/list`. This is the
    /// explicit `/resume` path, so it lazily starts the shared runtime; it
    /// pages through cursors, filters child/subagent sessions and other
    /// cwds, and returns newest-first summaries capped at 100 entries.
    pub async fn list_sessions_on_adapter(
        &self,
        cwd: &Path,
    ) -> anyhow::Result<Vec<AgentSessionSummary>> {
        let inner = Arc::clone(&self.inner);
        let (_, runtime, init) = inner.ensure_runtime(cwd, None).await.map_err(|err| {
            anyhow!(
                "无法列出 OpenCode 历史会话：{err}。请确认 OpenCode 已安装且支持 ACP；如未登录请在终端运行 `opencode auth login`"
            )
        })?;
        if !init.supports_list() {
            bail!(
                "当前 OpenCode 版本不支持历史会话列表（ACP 未声明 session/list 能力）；请升级 OpenCode 后重试"
            );
        }
        let target_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let mut cursor: Option<String> = None;
        let mut seen_cursors = std::collections::HashSet::new();
        let mut seen_ids = std::collections::HashSet::new();
        let mut sessions = Vec::new();
        const MAX_SESSIONS: usize = 100;
        loop {
            let response = runtime
                .list_sessions_page(Some(cwd.to_path_buf()), cursor.clone())
                .await
                .map_err(|err| {
                    anyhow!(
                        "OpenCode 历史会话列表失败：{}；如未登录请在终端运行 `opencode auth login`",
                        acp_error_message(&err)
                    )
                })?;
            for info in response.sessions {
                if sessions.len() >= MAX_SESSIONS {
                    break;
                }
                if info.is_child_session() {
                    continue;
                }
                let info_cwd =
                    std::fs::canonicalize(&info.cwd).unwrap_or_else(|_| info.cwd.clone());
                if info_cwd != target_cwd {
                    continue;
                }
                let id = info.session_id.0.to_string();
                if !seen_ids.insert(id.clone()) {
                    continue;
                }
                let title = info
                    .title
                    .filter(|title| !title.trim().is_empty())
                    .or_else(|| inner.session_title(&id));
                let updated_at = info
                    .updated_at
                    .as_deref()
                    .and_then(parse_session_updated_at);
                sessions.push(AgentSessionSummary {
                    id,
                    title,
                    updated_at,
                });
            }
            if sessions.len() >= MAX_SESSIONS {
                break;
            }
            let Some(next) = response.next_cursor.filter(|next| !next.trim().is_empty()) else {
                break;
            };
            if cursor.as_deref() == Some(next.as_str()) || !seen_cursors.insert(next.clone()) {
                break;
            }
            cursor = Some(next);
        }
        sessions.sort_by(|left, right| match (left.updated_at, right.updated_at) {
            (Some(a), Some(b)) => b.cmp(&a),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => left.id.cmp(&right.id),
        });
        Ok(sessions)
    }

    /// Close the shared ACP process/connection and clear cached state.
    pub async fn shutdown(&self) -> anyhow::Result<()> {
        self.inner.cancel_all_interactions().await;
        let slot = {
            let mut guard = self.inner.runtime.lock().await;
            let slot = guard.take();
            if slot.is_some() {
                self.inner.clear_loaded_and_active();
            }
            slot
        };
        self.inner.clear_caches();
        if let Some(slot) = slot {
            let info = slot.runtime.close().await;
            tracing::info!(
                runtime_id = slot.id,
                exit = %info,
                "closed OpenCode ACP runtime"
            );
        }
        Ok(())
    }
}

/// SDK server-request handler shared by the adapter's ACP runtime.
///
/// The runtime is shared across sessions, so the handler resolves the active
/// run for the request's session id at dispatch time. IM runs install an
/// `AcpRunInteraction` (the bridge broker); headless comment/meeting runs
/// have no handler and are decided by pure policy.
struct AdapterInteractionRouter {
    inner: std::sync::Weak<AdapterInner>,
}

/// Always emits `InteractionResolved` when a routed interaction future ends,
/// including cancellation/drop, so the idle watchdog cannot stay paused.
struct InteractionEventGuard {
    event_tx: mpsc::UnboundedSender<Vec<AgentEvent>>,
    request_id: String,
}

impl InteractionEventGuard {
    fn new(event_tx: mpsc::UnboundedSender<Vec<AgentEvent>>, request_id: String) -> Self {
        Self {
            event_tx,
            request_id,
        }
    }
}

impl Drop for InteractionEventGuard {
    fn drop(&mut self) {
        let _ = self.event_tx.send(vec![AgentEvent::InteractionResolved {
            request_id: std::mem::take(&mut self.request_id),
        }]);
    }
}

#[async_trait]
impl AcpServerRequestHandler for AdapterInteractionRouter {
    async fn request_permission(
        &self,
        request: RequestPermissionRequest,
    ) -> RequestPermissionOutcome {
        let Some(inner) = self.inner.upgrade() else {
            return RequestPermissionOutcome::Cancelled;
        };
        let session_id = request.session_id.0.to_string();
        let sequence = inner.next_interaction_id.fetch_add(1, Ordering::SeqCst) + 1;
        let dispatch = inner.interaction_dispatch(&session_id);
        let run_tag = dispatch.as_ref().map(|entry| entry.run_id).unwrap_or(0);
        let request_id = format!("acp-{run_tag}-{sequence}");
        let bridge_request = permission_request_from_sdk(request_id.clone(), request);
        let Some(dispatch) = dispatch else {
            // A cleaned-up/unknown session belongs to a finished, stopped, or
            // crashed run (or an unmapped child session): fail closed instead
            // of granting a fresh headless read-only decision.
            tracing::info!(
                session_id = %session_id,
                request_id = %request_id,
                tool_title = %tool_call_title(&bridge_request.tool_call),
                tool_kind = tool_kind_label(bridge_request.tool_call.fields.kind),
                reason = "unknown_or_finished_session",
                metric = "acp_permission_cancel",
                "ACP permission cancelled for unknown or finished session"
            );
            return RequestPermissionOutcome::Cancelled;
        };
        let _ = dispatch.event_tx.send(vec![AgentEvent::InteractionPending {
            request_id: request_id.clone(),
        }]);
        let _resolved_guard =
            InteractionEventGuard::new(dispatch.event_tx.clone(), request_id.clone());

        if let Some(interaction) = dispatch.interaction.clone() {
            sdk_permission_outcome(
                interaction
                    .handler
                    .request_permission(&interaction.ctx, bridge_request.clone())
                    .await,
            )
        } else {
            let decision = select_permission_decision(
                dispatch.access,
                &dispatch.cwd,
                &bridge_request.tool_call,
                &bridge_request.options,
                true,
            );
            let option_id = match decision {
                PermissionPolicyDecision::Selected { option_index, .. } => bridge_request
                    .options
                    .get(option_index)
                    .map(|option| option.option_id.clone())
                    .unwrap_or_default(),
                _ => String::new(),
            };
            tracing::info!(
                session_id = %session_id,
                run_id = dispatch.run_id,
                request_id = %request_id,
                tool_title = %tool_call_title(&bridge_request.tool_call),
                tool_kind = tool_kind_label(bridge_request.tool_call.fields.kind),
                option_id = %option_id,
                reason = decision.reason(),
                "ACP permission headless auto-decision"
            );
            policy_outcome(decision, &bridge_request.options)
        }
    }

    async fn create_elicitation(&self, request: CreateElicitationRequest) -> ElicitationAction {
        self.create_elicitation_with_raw_schema(request, None).await
    }

    async fn create_elicitation_with_raw_schema(
        &self,
        request: CreateElicitationRequest,
        raw_requested_schema: Option<Value>,
    ) -> ElicitationAction {
        let Some(inner) = self.inner.upgrade() else {
            tracing::info!(
                metric = "acp_elicitation_cancel",
                reason = "adapter_dropped",
                "ACP elicitation cancelled without card"
            );
            return ElicitationAction::Cancel;
        };
        let (session_id, _tool_call_id) = match &request.mode {
            ElicitationMode::Form(form) => match &form.scope {
                ElicitationScope::Session(scope) => (
                    scope.session_id.0.to_string(),
                    scope.tool_call_id.as_ref().map(|id| id.0.to_string()),
                ),
                _ => {
                    tracing::info!(
                        metric = "acp_elicitation_cancel",
                        reason = "missing_session",
                        "ACP elicitation cancelled without card: request scope has no session"
                    );
                    return ElicitationAction::Cancel;
                }
            },
            _ => {
                tracing::info!(
                    metric = "acp_elicitation_cancel",
                    reason = "non_form",
                    "ACP elicitation cancelled without card: non-form mode"
                );
                return ElicitationAction::Cancel;
            }
        };
        let sequence = inner.next_interaction_id.fetch_add(1, Ordering::SeqCst) + 1;
        let dispatch = inner.interaction_dispatch(&session_id);
        let run_tag = dispatch.as_ref().map(|entry| entry.run_id).unwrap_or(0);
        let request_id = format!("acp-{run_tag}-{sequence}");
        let bridge_request =
            match elicitation_request_from_sdk(request_id.clone(), request, raw_requested_schema) {
                Ok(request) => request,
                Err(rejection) => {
                    tracing::info!(
                        session_id = %session_id,
                        metric = "acp_elicitation_cancel",
                        reason = rejection.reason(),
                        "ACP elicitation cancelled without card: unsupported request mode/scope"
                    );
                    return ElicitationAction::Cancel;
                }
            };
        if let Err(err) = bridge_request.parse_form() {
            tracing::info!(
                session_id = %session_id,
                run_id = run_tag,
                request_id = %request_id,
                metric = "acp_elicitation_cancel",
                reason = "unsupported_schema",
                error = %err,
                "ACP elicitation cancelled without card: unsupported schema"
            );
            return ElicitationAction::Cancel;
        }
        let Some(dispatch) = dispatch else {
            tracing::info!(
                session_id = %session_id,
                request_id = %request_id,
                metric = "acp_elicitation_cancel",
                reason = "headless",
                "ACP elicitation cancelled without card: no active run for session"
            );
            return ElicitationAction::Cancel;
        };
        let Some(interaction) = dispatch.interaction.clone() else {
            tracing::info!(
                session_id = %session_id,
                run_id = dispatch.run_id,
                request_id = %request_id,
                metric = "acp_elicitation_cancel",
                reason = "headless",
                "ACP elicitation cancelled without card: headless run has no handler"
            );
            return ElicitationAction::Cancel;
        };
        let _ = dispatch.event_tx.send(vec![AgentEvent::InteractionPending {
            request_id: request_id.clone(),
        }]);
        let _resolved_guard = InteractionEventGuard::new(dispatch.event_tx.clone(), request_id);
        sdk_elicitation_outcome(
            interaction
                .handler
                .create_elicitation(&interaction.ctx, bridge_request)
                .await,
        )
    }
}

#[async_trait]
impl AgentAdapter for OpenCodeAdapter {
    fn kind(&self) -> AgentKind {
        AgentKind::Opencode
    }

    async fn availability(&self) -> AgentAvailability {
        self.check_availability().await
    }

    async fn capabilities(&self, project: Option<&Path>) -> AgentCapabilities {
        self.capabilities_for(project).await
    }

    async fn start_run(&self, request: AgentRunRequest) -> anyhow::Result<AgentProcess> {
        self.start_opencode_run(request).await
    }

    async fn apply_session_config(
        &self,
        session_id: &str,
        cwd: &Path,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> anyhow::Result<()> {
        self.apply_session_config_on_adapter(session_id, cwd, model, effort)
            .await
    }

    async fn list_sessions(&self, cwd: &Path) -> anyhow::Result<Vec<AgentSessionSummary>> {
        self.list_sessions_on_adapter(cwd).await
    }

    fn runtime_snapshot(
        &self,
        project: Option<&Path>,
        session_id: Option<&str>,
    ) -> AgentRuntimeSnapshot {
        self.runtime_snapshot_on_adapter(project, session_id)
    }

    async fn close(&self) -> anyhow::Result<()> {
        self.shutdown().await
    }
}

struct ActiveGuard {
    inner: Arc<AdapterInner>,
    session_id: String,
    run_id: u64,
    armed: bool,
}

impl ActiveGuard {
    fn reserve(inner: Arc<AdapterInner>, session_id: &str, run_id: u64) -> Option<Self> {
        if inner.reserve_active(session_id, run_id) {
            Some(Self {
                inner,
                session_id: session_id.to_string(),
                run_id,
                armed: true,
            })
        } else {
            None
        }
    }

    fn commit(mut self) {
        self.armed = false;
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        if self.armed {
            self.inner.release_active(&self.session_id, self.run_id);
        }
    }
}

struct RunControl {
    inner: Arc<AdapterInner>,
    session_id: String,
    run_id: u64,
    runtime: Arc<AcpRuntime>,
    prompt_task: StdMutex<Option<JoinHandle<()>>>,
    escalate_tx: mpsc::UnboundedSender<()>,
    prompt_aborted: AtomicBool,
    prompt_started: AtomicBool,
    done: watch::Sender<bool>,
    cancel_grace: Duration,
}

impl RunControl {
    fn is_done(&self) -> bool {
        *self.done.borrow()
    }

    fn mark_done(&self) {
        let _ = self.done.send_replace(true);
    }

    async fn wait_done(&self, timeout: Duration) -> bool {
        let mut rx = self.done.subscribe();
        if *rx.borrow() {
            return true;
        }
        matches!(
            tokio::time::timeout(timeout, rx.wait_for(|done| *done)).await,
            Ok(Ok(_))
        )
    }

    fn take_prompt_task(&self) -> Option<JoinHandle<()>> {
        lock(&self.prompt_task).take()
    }

    fn abort_prompt_for_cancel(&self) {
        self.prompt_aborted.store(true, Ordering::SeqCst);
        if let Some(handle) = self.take_prompt_task() {
            handle.abort();
        }
    }

    /// Send session-level cancel only while this run still owns the active
    /// guard for its session. Holding the guard lock during the synchronous
    /// notification queues the cancel before any successor run can send its
    /// prompt, preventing a finishing/dropped run from cancelling a newer run.
    fn cancel_session_if_active(&self) -> bool {
        let active = lock(&self.inner.active_prompts);
        if active
            .get(&self.session_id)
            .is_none_or(|active_run| *active_run != self.run_id)
        {
            return false;
        }
        if let Err(err) = self.runtime.cancel_session(self.session_id.clone()) {
            tracing::warn!(
                session_id = %self.session_id,
                error = %err,
                "failed to send ACP session/cancel"
            );
        }
        true
    }

    async fn cancel_interactions(&self) {
        self.inner
            .cancel_interactions_for_session(&self.session_id, self.run_id)
            .await;
    }
}

/// One ACP run handle exposed through `AgentProcess::from_acp`.
pub struct AcpRun {
    events: mpsc::UnboundedReceiver<Vec<AgentEvent>>,
    control: Arc<RunControl>,
}

impl AcpRun {
    pub async fn next_events(&mut self) -> Option<Vec<AgentEvent>> {
        self.events.recv().await
    }

    pub async fn respond_to_permission(
        &mut self,
        _request_id: &str,
        _response: PermissionResponse,
    ) -> anyhow::Result<()> {
        bail!(
            "ACP permission responses are handled by the ACP interaction broker, not AcpRun::respond_to_permission"
        )
    }

    pub async fn respond_to_question(
        &mut self,
        _request_id: &str,
        _raw_input: &Value,
        _answers: &[QuestionAnswer],
    ) -> anyhow::Result<()> {
        bail!(
            "ACP interactions are handled by the ACP interaction broker, not AcpRun::respond_to_question"
        )
    }

    pub async fn close_stdin(&mut self) {
        // The shared ACP process stays alive across runs; the adapter closes
        // its stdin on shutdown.
    }

    pub async fn finish(&mut self) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        while let Ok(batch) = self.events.try_recv() {
            events.extend(batch);
        }
        events
    }

    pub async fn kill(&mut self) {
        if self.control.is_done() {
            return;
        }
        self.control.cancel_interactions().await;
        if self.control.is_done() {
            return;
        }
        if !self.control.prompt_started.load(Ordering::SeqCst) {
            tracing::info!(
                session_id = %self.control.session_id,
                "ACP cancel before prompt request started; aborting prompt task"
            );
            self.control.abort_prompt_for_cancel();
            let _ = self.control.escalate_tx.send(());
            let _ = self.control.wait_done(Duration::from_secs(2)).await;
            return;
        }
        if !self.control.cancel_session_if_active() {
            // The actor already finished and released the active guard; never
            // send a session-level cancel that could hit a successor run.
            let _ = self.control.wait_done(self.control.cancel_grace).await;
            return;
        }
        if self.control.wait_done(self.control.cancel_grace).await {
            return;
        }
        if self.control.is_done() {
            return;
        }
        tracing::warn!(
            session_id = %self.control.session_id,
            grace_ms = self.control.cancel_grace.as_millis(),
            "ACP cancel grace elapsed; dropping prompt request to trigger $/cancel_request"
        );
        self.control.abort_prompt_for_cancel();
        let _ = self.control.escalate_tx.send(());
        let _ = self.control.wait_done(Duration::from_secs(2)).await;
    }
}

impl Drop for AcpRun {
    fn drop(&mut self) {
        if !self.control.is_done() {
            let _ = self.control.cancel_session_if_active();
            self.control.abort_prompt_for_cancel();
            let _ = self.control.escalate_tx.send(());
            let control = Arc::clone(&self.control);
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    control.cancel_interactions().await;
                });
            }
        }
    }
}

struct RunActor {
    inner: Arc<AdapterInner>,
    control: Arc<RunControl>,
    runtime: Arc<AcpRuntime>,
    session_id: String,
    cwd: PathBuf,
    translator: AcpTranslator,
    event_tx: mpsc::UnboundedSender<Vec<AgentEvent>>,
    updates_rx: mpsc::UnboundedReceiver<Value>,
    result_rx: mpsc::UnboundedReceiver<Result<PromptResponse, AcpError>>,
    escalate_rx: mpsc::UnboundedReceiver<()>,
    initial: Vec<AgentEvent>,
}

impl RunActor {
    async fn run(self) {
        let RunActor {
            inner,
            control,
            runtime,
            session_id,
            cwd,
            mut translator,
            event_tx,
            mut updates_rx,
            mut result_rx,
            mut escalate_rx,
            initial,
        } = self;
        let _ = event_tx.send(initial);

        let terminal_events = loop {
            // Drain any queued updates before considering the prompt result so
            // trailing chunks are never overtaken by a ready terminal result.
            if !drain_queued_updates(
                &mut updates_rx,
                &inner,
                &mut translator,
                &session_id,
                &cwd,
                &event_tx,
            ) {
                let _ = runtime.cancel_session(session_id.clone());
                break interrupted_done(&session_id);
            }
            tokio::select! {
                biased;
                update = updates_rx.recv() => match update {
                    Some(value) => {
                        if !handle_run_update(
                            &inner,
                            &mut translator,
                            &session_id,
                            &cwd,
                            &event_tx,
                            &value,
                        ) {
                            let _ = runtime.cancel_session(session_id.clone());
                            break interrupted_done(&session_id);
                        }
                    }
                    None => {
                        let info = runtime.wait_for_exit().await;
                        let result = tokio::time::timeout(
                            Duration::from_millis(250),
                            result_rx.recv(),
                        )
                        .await;
                        break match result {
                            Ok(Some(Ok(response))) => {
                                let _ = drain_queued_updates(
                                    &mut updates_rx,
                                    &inner,
                                    &mut translator,
                                    &session_id,
                                    &cwd,
                                    &event_tx,
                                );
                                finish_prompt_response(&mut translator, &response)
                            }
                            Ok(Some(Err(err))) => {
                                let _ = drain_queued_updates(
                                    &mut updates_rx,
                                    &inner,
                                    &mut translator,
                                    &session_id,
                                    &cwd,
                                    &event_tx,
                                );
                                prompt_error_events(&mut translator, &err)
                            }
                            _ => translator.fail(&format!("OpenCode ACP 进程已退出：{info}。请稍后重试。")),
                        };
                    }
                },
                result = result_rx.recv() => {
                    // Updates already enqueued before the response must be
                    // translated and emitted before the terminal event.
                    let _ = drain_queued_updates(
                        &mut updates_rx,
                        &inner,
                        &mut translator,
                        &session_id,
                        &cwd,
                        &event_tx,
                    );
                    break match result {
                        Some(Ok(response)) => finish_prompt_response(&mut translator, &response),
                        Some(Err(err)) => prompt_error_events(&mut translator, &err),
                        None => {
                            if control.prompt_aborted.load(Ordering::SeqCst) {
                                interrupted_done(&session_id)
                            } else {
                                translator.fail("OpenCode ACP prompt task ended unexpectedly")
                            }
                        }
                    };
                },
                _ = escalate_rx.recv() => {
                    let _ = drain_queued_updates(
                        &mut updates_rx,
                        &inner,
                        &mut translator,
                        &session_id,
                        &cwd,
                        &event_tx,
                    );
                    break interrupted_done(&session_id);
                }
            }
        };

        // Mark completion before releasing the active guard so a concurrent
        // kill()/Drop cannot issue a session-level cancel for a successor run.
        control.mark_done();
        inner
            .finish_run(&session_id, control.run_id, &cwd, &translator)
            .await;
        if let Some(handle) = control.take_prompt_task() {
            handle.abort();
        }
        if !terminal_events.is_empty() {
            let _ = event_tx.send(terminal_events);
        }
        drop(event_tx);
    }
}

fn update_changes_cached_state(value: &Value) -> bool {
    let update = value
        .get("params")
        .and_then(|params| params.get("update"))
        .or_else(|| value.get("update"))
        .unwrap_or(value);
    matches!(
        update.get("sessionUpdate").and_then(Value::as_str),
        Some(session_update_kind::CONFIG_OPTION_UPDATE)
            | Some(session_update_kind::AVAILABLE_COMMANDS_UPDATE)
            | Some(session_update_kind::SESSION_INFO_UPDATE)
    )
}

fn handle_run_update(
    inner: &AdapterInner,
    translator: &mut AcpTranslator,
    session_id: &str,
    cwd: &Path,
    event_tx: &mpsc::UnboundedSender<Vec<AgentEvent>>,
    value: &Value,
) -> bool {
    let events = translator.translate(value);
    if update_changes_cached_state(value) {
        inner.observe_live_state(session_id, cwd, translator);
    }
    events.is_empty() || event_tx.send(events).is_ok()
}

fn drain_queued_updates(
    updates_rx: &mut mpsc::UnboundedReceiver<Value>,
    inner: &AdapterInner,
    translator: &mut AcpTranslator,
    session_id: &str,
    cwd: &Path,
    event_tx: &mpsc::UnboundedSender<Vec<AgentEvent>>,
) -> bool {
    loop {
        match updates_rx.try_recv() {
            Ok(value) => {
                if !handle_run_update(inner, translator, session_id, cwd, event_tx, &value) {
                    return false;
                }
            }
            Err(_) => return true,
        }
    }
}

fn finish_prompt_response(
    translator: &mut AcpTranslator,
    response: &PromptResponse,
) -> Vec<AgentEvent> {
    match prompt_response_value(response) {
        Ok(value) => translator.finish_prompt(&value),
        Err(err) => translator.fail(&format!("无法解析 OpenCode prompt 响应：{err}")),
    }
}

fn prompt_error_events(translator: &mut AcpTranslator, err: &AcpError) -> Vec<AgentEvent> {
    match err {
        AcpError::Remote {
            code,
            message,
            data,
        } => {
            let value = crate::process::redact_json_value(
                &json!({ "code": code, "message": message, "data": data }),
            );
            translator.fail_with_error(&value)
        }
        AcpError::ProcessExited(info) => {
            translator.fail(&format!("OpenCode ACP 进程已退出：{info}。请稍后重试。"))
        }
        AcpError::Closed(message) => translator.fail(&format!(
            "OpenCode ACP 连接已关闭：{}。请稍后重试。",
            crate::process::redact_for_log(message, 1024)
        )),
        other => translator.fail(&format!("OpenCode 请求失败：{}", acp_error_message(other))),
    }
}

fn interrupted_done(session_id: &str) -> Vec<AgentEvent> {
    vec![AgentEvent::Done {
        session_id: Some(session_id.to_string()),
        thread_id: None,
        termination_reason: TerminationReason::Interrupted,
    }]
}

fn acp_error_message(err: &AcpError) -> String {
    let message = match err {
        AcpError::Spawn(message) => format!("进程启动失败：{message}"),
        AcpError::Initialize(message) => format!("ACP 初始化失败（需要协议 v1）：{message}"),
        AcpError::Protocol(message) => format!("ACP 协议错误：{message}"),
        AcpError::Unsupported(message) => format!("不支持的操作：{message}"),
        AcpError::Timeout { operation, timeout } => format!("请求超时（{operation}, {timeout:?}）"),
        AcpError::Closed(message) => format!("ACP 连接已关闭：{message}"),
        AcpError::ProcessExited(info) => format!("ACP 进程已退出：{info}"),
        AcpError::Transport(message) => format!("传输错误：{message}"),
        AcpError::Remote {
            code,
            message,
            data,
        } => format_acp_error(&crate::process::redact_json_value(&json!({
            "code": code,
            "message": message,
            "data": data,
        }))),
    };
    crate::process::redact_for_log(&message, 1024)
}

fn startup_error(binary: &Path, err: AcpError) -> anyhow::Error {
    let detail = acp_error_message(&err);
    anyhow!(
        "无法启动 OpenCode ACP（{}）：{detail}。请确认 `{}` 可执行且支持 `acp --help`，必要时运行 `opencode auth login`，或通过 OPENCODE_BIN / agents.binaries.opencode 指定二进制路径",
        binary.display(),
        binary.display()
    )
}

fn session_new_error(err: &AcpError) -> anyhow::Error {
    anyhow!("OpenCode 创建会话失败：{}", acp_error_message(err))
}

fn session_restore_error(session_id: &str, operation: &str, err: &AcpError) -> anyhow::Error {
    anyhow!(
        "OpenCode 恢复会话 {session_id} 失败（{operation}）：{}",
        acp_error_message(err)
    )
}

fn session_restore_fallback_error(
    session_id: &str,
    resume_err: &AcpError,
    load_err: &AcpError,
) -> anyhow::Error {
    anyhow!(
        "OpenCode 恢复会话 {session_id} 失败：session/resume 错误（{}），session/load 错误（{}）",
        acp_error_message(resume_err),
        acp_error_message(load_err)
    )
}

fn parse_session_config_options<T: serde::Serialize>(response: &T) -> Vec<ConfigOption> {
    let value = serde_json::to_value(response).unwrap_or(Value::Null);
    parse_config_options_from_value(&value)
}

fn parse_config_options_from_value(value: &Value) -> Vec<ConfigOption> {
    value
        .get("configOptions")
        .or_else(|| value.get("config_options"))
        .cloned()
        .and_then(|options| serde_json::from_value::<Vec<ConfigOption>>(options).ok())
        .unwrap_or_default()
}

#[derive(Clone, Copy)]
enum ConfigTarget {
    Model,
    Effort,
}

impl ConfigTarget {
    fn matches(self, option: &ConfigOption) -> bool {
        match self {
            Self::Model => option_is_model(option),
            Self::Effort => option_is_effort(option),
        }
    }

    fn default_id(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Effort => "effort",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Effort => "effort",
        }
    }

    fn display_label(self) -> &'static str {
        match self {
            Self::Model => "模型",
            Self::Effort => "思考强度",
        }
    }
}

fn option_is_model(option: &ConfigOption) -> bool {
    option.id.eq_ignore_ascii_case("model")
        || option
            .category
            .as_deref()
            .is_some_and(|category| category.eq_ignore_ascii_case("model"))
}

fn option_is_effort(option: &ConfigOption) -> bool {
    let id = option.id.to_ascii_lowercase();
    if id == "effort" || id == "thought_level" {
        return true;
    }
    option.category.as_deref().is_some_and(|category| {
        matches!(
            category.to_ascii_lowercase().as_str(),
            "thought_level" | "reasoning_effort" | "effort"
        )
    })
}

async fn apply_config_choice(
    runtime: &AcpRuntime,
    session_id: &str,
    current: &[ConfigOption],
    target: ConfigTarget,
    value: &str,
) -> anyhow::Result<(Vec<ConfigOption>, Option<String>)> {
    let Some(option) = current.iter().find(|option| target.matches(option)) else {
        let notice = format!(
            "OpenCode 未提供{}配置项，无法应用 `{value}`，已回落默认（可通过 `/session {} default` 清除该设置）",
            target.display_label(),
            target.label()
        );
        return Ok((current.to_vec(), Some(notice)));
    };
    let available = option.options.iter().any(|choice| choice.value == value)
        || option.current_string() == Some(value);
    if !available {
        let fallback = option
            .current_string()
            .map(|current| format!("默认 `{current}`"))
            .unwrap_or_else(|| "默认".to_string());
        let choices = option
            .options
            .iter()
            .map(|choice| choice.value.trim())
            .filter(|choice| !choice.is_empty())
            .collect::<Vec<_>>();
        let mut notice = format!(
            "OpenCode 不支持{} `{value}`，已回落{fallback}",
            target.display_label()
        );
        if !choices.is_empty() {
            notice.push_str(&format!("；可选值：{}", choices.join(", ")));
        }
        notice.push_str(&format!(
            "（可通过 `/session {} default` 清除该设置）",
            target.label()
        ));
        return Ok((current.to_vec(), Some(notice)));
    }
    if option.current_string() == Some(value) {
        return Ok((current.to_vec(), None));
    }
    let config_id = if option.id.is_empty() {
        target.default_id()
    } else {
        option.id.as_str()
    };
    let response = runtime
        .set_config_option_value(session_id.to_string(), config_id.to_string(), value)
        .await
        .map_err(|err| {
            anyhow!(
                "应用 OpenCode {} 配置 `{value}` 失败：{}",
                target.label(),
                acp_error_message(&err)
            )
        })?;
    let updated = parse_session_config_options(&response);
    if updated.is_empty() {
        Ok((current.to_vec(), None))
    } else {
        Ok((updated, None))
    }
}

fn parse_session_updated_at(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(millis) = trimmed.parse::<i64>() {
        return Some(millis);
    }
    chrono::DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|timestamp| timestamp.timestamp_millis())
}

fn model_effort_options(options: &[ConfigOption]) -> (Vec<AgentOption>, Vec<AgentOption>) {
    let mut models = vec![default_option()];
    let mut efforts = vec![default_option()];
    for option in options {
        let is_model = option_is_model(option);
        let is_effort = !is_model && option_is_effort(option);
        if !is_model && !is_effort {
            continue;
        }
        let target = if is_model { &mut models } else { &mut efforts };
        for choice in &option.options {
            let value = choice.value.trim();
            if value.is_empty() {
                continue;
            }
            if target
                .iter()
                .any(|existing| existing.id.as_deref() == Some(value))
            {
                continue;
            }
            let label = if choice.name.trim().is_empty() {
                value.to_string()
            } else {
                choice.name.clone()
            };
            target.push(AgentOption {
                id: Some(value.to_string()),
                label,
                is_default: false,
            });
        }
    }
    (models, efforts)
}

fn build_prompt_blocks(
    request: &AgentRunRequest,
    supports_image: bool,
) -> Vec<crate::acp::ContentBlock> {
    let context = BridgePromptContext {
        bot_open_id: request.bot_open_id.clone(),
        bot_name: request.bot_name.clone(),
    };
    let system_prompt = build_bridge_system_prompt(Some(&context));
    let mut text = format!("{system_prompt}\n\n{}", request.prompt);
    let mut blocks = Vec::new();
    if supports_image {
        let mut images = Vec::new();
        for path in &request.images {
            match std::fs::read(path) {
                Ok(bytes) => {
                    let mime = image_mime_for_path(Path::new(path));
                    images.push(image_block(base64_encode(&bytes), mime));
                }
                Err(err) => {
                    tracing::warn!(
                        path = %path,
                        error = %err,
                        "cannot read image for ACP prompt; keeping path as text"
                    );
                    append_image_paths(&mut text, std::slice::from_ref(path));
                }
            }
        }
        blocks.push(text_block(text));
        blocks.extend(images);
    } else {
        append_image_paths(&mut text, &request.images);
        blocks.push(text_block(text));
    }
    blocks
}

fn append_image_paths(text: &mut String, images: &[String]) {
    let missing: Vec<&String> = images
        .iter()
        .filter(|path| !text.contains(path.as_str()))
        .collect();
    if missing.is_empty() {
        return;
    }
    text.push_str("\n\nImages:\n");
    for path in missing {
        text.push_str("- ");
        text.push_str(path);
        text.push('\n');
    }
}

fn image_mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        _ => "image/png",
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn probe_command(binary: &Path, args: &[&str]) -> Result<Command, String> {
    #[cfg(windows)]
    {
        if crate::detect::needs_cmd_shim(binary) {
            let owned: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let mut command = crate::process::cmd_shim_tokio_command(binary, &owned, &cwd)?;
            crate::process::apply_agent_env(&mut command, &std::collections::BTreeMap::new());
            crate::process::configure_process_group(&mut command);
            return Ok(command);
        }
    }
    let mut command = Command::new(binary);
    command.args(args);
    crate::process::apply_agent_env(&mut command, &std::collections::BTreeMap::new());
    crate::process::configure_process_group(&mut command);
    Ok(command)
}

async fn run_probe(binary: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut command = probe_command(binary, args)?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut attempts = 0u8;
    let child = loop {
        match command.spawn() {
            Ok(child) => break child,
            Err(err) if err.raw_os_error() == Some(26) && attempts < 10 => {
                // Freshly written executable scripts can transiently fail with
                // ETXTBSY while another writer's descriptor is closing.
                attempts += 1;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(err) => return Err(format!("cannot spawn: {err}")),
        }
    };
    let pid = child.id().unwrap_or(0);
    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(result) => {
            if pid != 0 {
                crate::process::cleanup_process_group(pid).await;
            }
            result.map_err(|err| format!("failed waiting for process: {err}"))?
        }
        Err(_) => {
            if pid != 0 {
                crate::process::kill_process_tree(pid, true).await;
            }
            return Err(format!("timed out after {}ms", timeout.as_millis()));
        }
    };
    let combined = combined_output(&output.stdout, &output.stderr);
    if output.status.success() {
        Ok(combined)
    } else if combined.is_empty() {
        Err(format!("exited with {}", output.status))
    } else {
        Err(format!("exited with {}: {combined}", output.status))
    }
}

fn combined_output(stdout: &[u8], stderr: &[u8]) -> String {
    let out = String::from_utf8_lossy(stdout).trim().to_string();
    let err = String::from_utf8_lossy(stderr).trim().to_string();
    let combined = match (out.is_empty(), err.is_empty()) {
        (true, true) => String::new(),
        (false, true) => out,
        (true, false) => err,
        (false, false) => format!("{out} {err}"),
    };
    crate::process::redact_for_log(&combined, 2048)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::acp::InitializeResponse;
    use agent_client_protocol::{
        Agent, Channel, Client, ConnectTo, Error as SdkError, UntypedMessage,
        on_receive_notification, on_receive_request, v1,
        v1::schema::{
            CreateElicitationResponse, InitializeRequest, ListSessionsRequest,
            ListSessionsResponse, LoadSessionRequest, LoadSessionResponse, NewSessionRequest,
            NewSessionResponse, PromptRequest, ResumeSessionRequest, ResumeSessionResponse,
            SessionNotification, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse,
            StopReason,
        },
    };
    use serde_json::{Value, json};
    use tokio::sync::{Barrier, Notify};
    use tokio::task::JoinHandle;

    use crate::acp_client::{AcpError, AcpRuntime, AcpServerRequestHandler, AcpSpawnOptions};
    use crate::agent_registry::{AgentAdapter, AgentRegistry, AgentRunRequest};
    use larkline_core::domain::permission::RunPermissions;

    use super::*;

    #[derive(Debug, Clone, Default)]
    struct FakeCalls {
        initialize_request: Option<Value>,
        new_cwds: Vec<String>,
        resumed: Vec<(String, String)>,
        loaded: Vec<(String, String)>,
        set_configs: Vec<(String, String, Value)>,
        list_requests: Vec<Value>,
        prompts: Vec<(String, Value)>,
        notifications: Vec<(String, Value)>,
        permission_responses: Vec<Value>,
        elicitation_responses: Vec<Value>,
    }

    enum PromptScript {
        EndTurn {
            updates: Vec<Value>,
        },
        WaitCancel {
            updates: Vec<Value>,
        },
        Hang,
        BarrierEndTurn {
            barrier: Arc<Barrier>,
            text: String,
            other: Option<(String, String)>,
        },
        RemoteError {
            code: i32,
            message: String,
        },
        NotifyEndTurn {
            release: Arc<Notify>,
            text: String,
        },
        CancelOrEndTurn {
            release: Arc<Notify>,
            text: String,
        },
        PermissionGate {
            request: Value,
            before_updates: Vec<Value>,
            while_pending_updates: Vec<Value>,
            after_updates: Vec<Value>,
        },
        ElicitationGate {
            request: Value,
            before_updates: Vec<Value>,
            while_pending_updates: Vec<Value>,
            after_updates: Vec<Value>,
        },
    }

    #[derive(Debug, Clone)]
    enum TestSignal {
        PromptStarted(String),
    }

    #[derive(Clone)]
    struct FakeAgent {
        inner: Arc<FakeAgentInner>,
    }

    struct FakeAgentInner {
        init: InitializeResponse,
        new_session_id: String,
        config_options: StdMutex<Option<Value>>,
        list_responses: StdMutex<VecDeque<Value>>,
        scripts: StdMutex<HashMap<String, VecDeque<PromptScript>>>,
        calls: StdMutex<FakeCalls>,
        signal_tx: mpsc::UnboundedSender<TestSignal>,
        cancel_watches: StdMutex<HashMap<String, watch::Sender<bool>>>,
        resume_fails: AtomicBool,
    }

    impl FakeAgent {
        fn new(
            init: InitializeResponse,
            new_session_id: &str,
            config_options: Option<Value>,
            signal_tx: mpsc::UnboundedSender<TestSignal>,
        ) -> Self {
            Self {
                inner: Arc::new(FakeAgentInner {
                    init,
                    new_session_id: new_session_id.to_string(),
                    config_options: StdMutex::new(config_options),
                    list_responses: StdMutex::new(VecDeque::new()),
                    scripts: StdMutex::new(HashMap::new()),
                    calls: StdMutex::new(FakeCalls::default()),
                    signal_tx,
                    cancel_watches: StdMutex::new(HashMap::new()),
                    resume_fails: AtomicBool::new(false),
                }),
            }
        }

        fn set_resume_fails(&self, value: bool) {
            self.inner.resume_fails.store(value, Ordering::SeqCst);
        }

        fn add_list_response(&self, response: Value) {
            lock(&self.inner.list_responses).push_back(response);
        }

        fn add_script(&self, session_id: &str, script: PromptScript) {
            self.ensure_cancel_watch(session_id);
            lock(&self.inner.scripts)
                .entry(session_id.to_string())
                .or_default()
                .push_back(script);
        }

        fn take_script(&self, session_id: &str) -> PromptScript {
            let mut scripts = lock(&self.inner.scripts);
            scripts
                .get_mut(session_id)
                .and_then(|queue| queue.pop_front())
                .unwrap_or(PromptScript::EndTurn {
                    updates: Vec::new(),
                })
        }

        fn ensure_cancel_watch(&self, session_id: &str) {
            let mut watches = lock(&self.inner.cancel_watches);
            watches
                .entry(session_id.to_string())
                .or_insert_with(|| watch::channel(false).0);
        }

        fn cancel_sender(&self, session_id: &str) -> watch::Sender<bool> {
            self.ensure_cancel_watch(session_id);
            lock(&self.inner.cancel_watches)
                .get(session_id)
                .cloned()
                .expect("cancel watch exists")
        }

        fn new_session_response(&self) -> NewSessionResponse {
            let options = lock(&self.inner.config_options).clone();
            let mut value = json!({ "sessionId": self.inner.new_session_id });
            if let Some(options) = options {
                value["configOptions"] = options;
            }
            serde_json::from_value(value).expect("valid new session response")
        }

        fn load_response(&self) -> LoadSessionResponse {
            let options = lock(&self.inner.config_options).clone();
            match options {
                Some(options) => serde_json::from_value(json!({
                    "configOptions": options
                }))
                .expect("valid load session response"),
                None => LoadSessionResponse::new(),
            }
        }

        fn resume_response(&self) -> ResumeSessionResponse {
            let options = lock(&self.inner.config_options).clone();
            match options {
                Some(options) => serde_json::from_value(json!({
                    "configOptions": options
                }))
                .expect("valid resume session response"),
                None => ResumeSessionResponse::new(),
            }
        }

        fn set_config_response(&self) -> SetSessionConfigOptionResponse {
            let options = lock(&self.inner.config_options).clone();
            match options {
                Some(options) => serde_json::from_value(json!({
                    "configOptions": options
                }))
                .expect("valid set config response"),
                None => SetSessionConfigOptionResponse::new(vec![]),
            }
        }
    }

    type CallsGuard<'a> = std::sync::MutexGuard<'a, FakeCalls>;

    fn calls(agent: &FakeAgent) -> CallsGuard<'_> {
        lock(&agent.inner.calls)
    }

    fn text_chunk_update(text: &str) -> Value {
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": text }
        })
    }

    fn send_updates(
        connection: &v1::ConnectionTo<Client>,
        session_id: &str,
        updates: &[Value],
    ) -> Result<(), SdkError> {
        for update in updates {
            let notification: SessionNotification = serde_json::from_value(json!({
                "sessionId": session_id,
                "update": update,
            }))
            .expect("valid fake session update");
            connection.send_notification(notification)?;
        }
        Ok(())
    }

    async fn run_fake_agent<T>(agent: FakeAgent, transport: T)
    where
        T: ConnectTo<Agent> + 'static,
    {
        let _ = Agent
            .v1()
            .on_receive_request(
                {
                    let agent = agent.clone();
                    async move |request: InitializeRequest,
                                responder: v1::Responder<InitializeResponse>,
                                _cx: v1::ConnectionTo<Client>| {
                        calls(&agent).initialize_request = serde_json::to_value(&request).ok();
                        responder.respond(agent.inner.init.clone())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                {
                    let agent = agent.clone();
                    async move |request: NewSessionRequest,
                                responder: v1::Responder<NewSessionResponse>,
                                _cx: v1::ConnectionTo<Client>| {
                        calls(&agent)
                            .new_cwds
                            .push(request.cwd.to_string_lossy().into_owned());
                        responder.respond(agent.new_session_response())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                {
                    let agent = agent.clone();
                    async move |request: LoadSessionRequest,
                                responder: v1::Responder<LoadSessionResponse>,
                                _cx: v1::ConnectionTo<Client>| {
                        calls(&agent).loaded.push((
                            request.session_id.0.to_string(),
                            request.cwd.to_string_lossy().into_owned(),
                        ));
                        responder.respond(agent.load_response())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                {
                    let agent = agent.clone();
                    async move |request: ResumeSessionRequest,
                                responder: v1::Responder<ResumeSessionResponse>,
                                _cx: v1::ConnectionTo<Client>| {
                        calls(&agent).resumed.push((
                            request.session_id.0.to_string(),
                            request.cwd.to_string_lossy().into_owned(),
                        ));
                        if agent.inner.resume_fails.load(Ordering::SeqCst) {
                            responder.respond_with_error(SdkError::new(
                                agent_client_protocol::ErrorCode::INTERNAL_ERROR,
                                "simulated resume failure",
                            ))
                        } else {
                            responder.respond(agent.resume_response())
                        }
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                {
                    let agent = agent.clone();
                    async move |request: ListSessionsRequest,
                                responder: v1::Responder<ListSessionsResponse>,
                                _cx: v1::ConnectionTo<Client>| {
                        calls(&agent)
                            .list_requests
                            .push(serde_json::to_value(&request).unwrap_or(Value::Null));
                        let response = lock(&agent.inner.list_responses)
                            .pop_front()
                            .map(|value| {
                                serde_json::from_value::<ListSessionsResponse>(value)
                                    .expect("valid list sessions fixture")
                            })
                            .unwrap_or_else(|| ListSessionsResponse::new(vec![]));
                        responder.respond(response)
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                {
                    let agent = agent.clone();
                    async move |request: SetSessionConfigOptionRequest,
                                responder: v1::Responder<SetSessionConfigOptionResponse>,
                                _cx: v1::ConnectionTo<Client>| {
                        calls(&agent).set_configs.push((
                            request.session_id.0.to_string(),
                            request.config_id.0.to_string(),
                            serde_json::to_value(&request.value).unwrap_or(Value::Null),
                        ));
                        responder.respond(agent.set_config_response())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                {
                    let agent = agent.clone();
                    async move |request: PromptRequest,
                                responder: v1::Responder<PromptResponse>,
                                cx: v1::ConnectionTo<Client>| {
                        let session_id = request.session_id.0.to_string();
                        let blocks = serde_json::to_value(&request.prompt).unwrap_or(Value::Null);
                        calls(&agent).prompts.push((session_id.clone(), blocks));
                        let _ = agent
                            .inner
                            .signal_tx
                            .send(TestSignal::PromptStarted(session_id.clone()));
                        let script = agent.take_script(&session_id);
                        let script_agent = agent.clone();
                        let cancel_rx = agent.cancel_sender(&session_id).subscribe();
                        let connection = cx.clone();
                        cx.spawn(async move {
                            let mut cancel_rx = cancel_rx;
                            match script {
                                PromptScript::EndTurn { updates } => {
                                    send_updates(&connection, &session_id, &updates)?;
                                    responder.respond(PromptResponse::new(StopReason::EndTurn))?;
                                }
                                PromptScript::WaitCancel { updates } => {
                                    send_updates(&connection, &session_id, &updates)?;
                                    let _ = cancel_rx.wait_for(|cancelled| *cancelled).await;
                                    responder
                                        .respond(PromptResponse::new(StopReason::Cancelled))?;
                                }
                                PromptScript::Hang => {
                                    std::future::pending::<()>().await;
                                }
                                PromptScript::BarrierEndTurn {
                                    barrier,
                                    text,
                                    other,
                                } => {
                                    barrier.wait().await;
                                    send_updates(
                                        &connection,
                                        &session_id,
                                        &[text_chunk_update(&text)],
                                    )?;
                                    if let Some((other_session, other_text)) = other {
                                        send_updates(
                                            &connection,
                                            &other_session,
                                            &[text_chunk_update(&other_text)],
                                        )?;
                                    }
                                    responder.respond(PromptResponse::new(StopReason::EndTurn))?;
                                }
                                PromptScript::RemoteError { code, message } => {
                                    responder.respond_with_error(SdkError::new(
                                        agent_client_protocol::ErrorCode::new(code),
                                        message,
                                    ))?;
                                }
                                PromptScript::NotifyEndTurn { release, text } => {
                                    release.notified().await;
                                    send_updates(
                                        &connection,
                                        &session_id,
                                        &[text_chunk_update(&text)],
                                    )?;
                                    responder.respond(PromptResponse::new(StopReason::EndTurn))?;
                                }
                                PromptScript::CancelOrEndTurn { release, text } => {
                                    let mut wait_cancel = cancel_rx.clone();
                                    let cancelled = tokio::select! {
                                        _ = wait_cancel.wait_for(|cancelled| *cancelled) => true,
                                        _ = release.notified() => *cancel_rx.borrow(),
                                    };
                                    if cancelled {
                                        responder
                                            .respond(PromptResponse::new(StopReason::Cancelled))?;
                                    } else {
                                        send_updates(
                                            &connection,
                                            &session_id,
                                            &[text_chunk_update(&text)],
                                        )?;
                                        responder
                                            .respond(PromptResponse::new(StopReason::EndTurn))?;
                                    }
                                }
                                PromptScript::PermissionGate {
                                    request,
                                    before_updates,
                                    while_pending_updates,
                                    after_updates,
                                } => {
                                    send_updates(&connection, &session_id, &before_updates)?;
                                    let permission_request: RequestPermissionRequest =
                                        serde_json::from_value(request)
                                            .expect("valid permission request script");
                                    let permission_pending =
                                        connection.send_request(permission_request);
                                    send_updates(&connection, &session_id, &while_pending_updates)?;
                                    let permission_response =
                                        permission_pending.block_task().await?;
                                    calls(&script_agent).permission_responses.push(
                                        serde_json::to_value(&permission_response)
                                            .unwrap_or(Value::Null),
                                    );
                                    send_updates(&connection, &session_id, &after_updates)?;
                                    responder.respond(PromptResponse::new(StopReason::EndTurn))?;
                                }
                                PromptScript::ElicitationGate {
                                    request,
                                    before_updates,
                                    while_pending_updates,
                                    after_updates,
                                } => {
                                    send_updates(&connection, &session_id, &before_updates)?;
                                    // Send raw wire JSON instead of a typed SDK
                                    // request so tests exercise the real schema
                                    // boundary (including keywords or shapes the
                                    // SDK typed schema would drop or reject).
                                    let elicitation_pending = connection.send_request(
                                        UntypedMessage::new("elicitation/create", request)?,
                                    );
                                    send_updates(&connection, &session_id, &while_pending_updates)?;
                                    let elicitation_response =
                                        elicitation_pending.block_task().await?;
                                    let elicitation_response: CreateElicitationResponse =
                                        serde_json::from_value(elicitation_response)
                                            .expect("valid elicitation response");
                                    calls(&script_agent).elicitation_responses.push(
                                        serde_json::to_value(&elicitation_response)
                                            .unwrap_or(Value::Null),
                                    );
                                    send_updates(&connection, &session_id, &after_updates)?;
                                    responder.respond(PromptResponse::new(StopReason::EndTurn))?;
                                }
                            }
                            Ok(())
                        })?;
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_notification(
                {
                    let agent = agent.clone();
                    async move |notification: UntypedMessage, _cx: v1::ConnectionTo<Client>| {
                        let method = notification.method.clone();
                        let params = notification.params.clone();
                        calls(&agent)
                            .notifications
                            .push((method.clone(), params.clone()));
                        if method == "session/cancel" {
                            let session = params
                                .get("sessionId")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let sender = agent.cancel_sender(session);
                            let _ = sender.send_replace(true);
                        }
                        Ok(())
                    }
                },
                on_receive_notification!(),
            )
            .connect_to(transport)
            .await;
    }

    struct FakeFactory {
        agent: FakeAgent,
        starts: AtomicU64,
        fail_next: AtomicBool,
        protocol_fail_next: AtomicBool,
        agent_tasks: StdMutex<Vec<JoinHandle<()>>>,
    }

    impl FakeFactory {
        fn new(agent: FakeAgent) -> Arc<Self> {
            Arc::new(Self {
                agent,
                starts: AtomicU64::new(0),
                fail_next: AtomicBool::new(false),
                protocol_fail_next: AtomicBool::new(false),
                agent_tasks: StdMutex::new(Vec::new()),
            })
        }

        fn set_fail_next(&self, value: bool) {
            self.fail_next.store(value, Ordering::SeqCst);
        }

        fn set_protocol_fail_next(&self, value: bool) {
            self.protocol_fail_next.store(value, Ordering::SeqCst);
        }

        fn crash_agent(&self) {
            let mut tasks = lock(&self.agent_tasks);
            for task in tasks.drain(..) {
                task.abort();
            }
        }
    }

    #[async_trait]
    impl OpenCodeRuntimeFactory for FakeFactory {
        async fn start(
            &self,
            _options: AcpSpawnOptions,
            handler: Arc<dyn AcpServerRequestHandler>,
        ) -> Result<AcpRuntime, AcpError> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return Err(AcpError::Spawn("simulated spawn failure".into()));
            }
            if self.protocol_fail_next.swap(false, Ordering::SeqCst) {
                return Err(AcpError::Protocol(
                    "unsupported ACP protocol version 2 (expected 1)".into(),
                ));
            }
            let (client_transport, agent_transport) = Channel::duplex();
            let agent = self.agent.clone();
            let handle = tokio::spawn(async move {
                run_fake_agent(agent, agent_transport).await;
            });
            lock(&self.agent_tasks).push(handle);
            AcpRuntime::start_transport(client_transport, handler).await
        }
    }

    fn test_adapter(
        factory: Arc<FakeFactory>,
        binary: &Path,
        cancel_grace: Duration,
    ) -> OpenCodeAdapter {
        let overrides: BinaryOverrides = Arc::new(RwLock::new(BTreeMap::from([(
            AgentKind::Opencode,
            binary.to_path_buf(),
        )])));
        let factory: Arc<dyn OpenCodeRuntimeFactory> = factory;
        OpenCodeAdapter::with_parts(overrides, factory, cancel_grace)
    }

    fn test_request(cwd: &Path) -> AgentRunRequest {
        AgentRunRequest {
            kind: AgentKind::Opencode,
            binary: None,
            cwd: cwd.to_path_buf(),
            prompt: "hello <world>".into(),
            session_id: None,
            model: None,
            effort: None,
            permissions: RunPermissions::default(),
            approvals: false,
            images: Vec::new(),
            bot_open_id: None,
            bot_name: None,
            acp_interaction: None,
        }
    }

    #[cfg(unix)]
    fn write_probe_script(dir: &Path, name: &str, acp_help_ok: bool) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        let body = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"opencode test\"; exit 0; fi\nif [ \"$1\" = \"acp\" ] && [ \"$2\" = \"--help\" ]; then exit {}; fi\nexit 0\n",
            if acp_help_ok { 0 } else { 1 }
        );
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    fn test_adapter_with_script(
        factory: Arc<FakeFactory>,
        script: &Path,
        cancel_grace: Duration,
    ) -> OpenCodeAdapter {
        test_adapter(factory, script, cancel_grace)
    }

    fn init_response_version(
        protocol_version: u16,
        image: bool,
        resume: bool,
        load: bool,
    ) -> InitializeResponse {
        let mut session_caps = serde_json::Map::new();
        if resume {
            session_caps.insert("resume".into(), json!({}));
        }
        if load {
            session_caps.insert("loadSession".into(), json!(true));
        }
        let response: InitializeResponse = serde_json::from_value(json!({
            "protocolVersion": protocol_version,
            "agentCapabilities": {
                "loadSession": load,
                "promptCapabilities": {
                    "image": image,
                    "audio": false,
                    "embeddedContext": true
                },
                "sessionCapabilities": Value::Object(session_caps),
            },
            "authMethods": [],
            "agentInfo": { "name": "FakeOpenCode", "version": "test" }
        }))
        .expect("valid fake initialize response");
        assert_eq!(response.protocol_version.as_u16(), protocol_version);
        response
    }

    fn init_response(image: bool, resume: bool, load: bool) -> InitializeResponse {
        init_response_version(1, image, resume, load)
    }

    fn init_response_with_list(image: bool, resume: bool, load: bool) -> InitializeResponse {
        let mut value = serde_json::to_value(init_response(image, resume, load))
            .expect("serialize fake initialize response");
        value["agentCapabilities"]["sessionCapabilities"]["list"] = json!({});
        serde_json::from_value(value).expect("valid fake initialize response with list")
    }

    fn sample_config_options() -> Value {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "p/m1",
                "options": [
                    { "value": "p/m1", "name": "Model 1" },
                    { "value": "p/m2", "name": "Model 2" }
                ]
            },
            {
                "id": "effort",
                "name": "Effort",
                "category": "thought_level",
                "type": "select",
                "currentValue": "low",
                "options": [
                    { "value": "low", "name": "Low" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    }

    async fn next_signal(rx: &mut mpsc::UnboundedReceiver<TestSignal>, label: &str) -> TestSignal {
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
            .unwrap_or_else(|| panic!("signal channel closed while waiting for {label}"))
    }

    async fn wait_prompt_started(rx: &mut mpsc::UnboundedReceiver<TestSignal>, session_id: &str) {
        loop {
            match next_signal(rx, "prompt started").await {
                TestSignal::PromptStarted(id) if id == session_id => return,
                _ => {}
            }
        }
    }

    async fn next_event_batch(process: &mut AgentProcess) -> Option<Vec<AgentEvent>> {
        tokio::time::timeout(Duration::from_secs(3), process.next_events())
            .await
            .expect("timed out waiting for agent event")
    }

    async fn collect_until_terminal(process: &mut AgentProcess) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        loop {
            match next_event_batch(process).await {
                Some(batch) => {
                    let terminal = batch.iter().any(|event| {
                        matches!(event, AgentEvent::Done { .. } | AgentEvent::Error { .. })
                    });
                    events.extend(batch);
                    if terminal {
                        return events;
                    }
                }
                None => panic!("event stream ended without a terminal event"),
            }
        }
    }

    fn event_text(events: &[AgentEvent]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Text { delta } => Some(delta.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }

    fn terminal_reason(events: &[AgentEvent]) -> Option<TerminationReason> {
        events.iter().rev().find_map(|event| match event {
            AgentEvent::Done {
                termination_reason, ..
            }
            | AgentEvent::Error {
                termination_reason, ..
            } => Some(*termination_reason),
            _ => None,
        })
    }

    fn error_message(events: &[AgentEvent]) -> Option<String> {
        events.iter().rev().find_map(|event| match event {
            AgentEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn availability_probes_are_short_lived_and_capabilities_do_not_start_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let good = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "ses_1", None, tx);
        let factory = FakeFactory::new(agent);
        let adapter = test_adapter_with_script(factory.clone(), &good, Duration::from_millis(50));

        let availability = adapter.availability().await;
        assert!(availability.available, "{availability:?}");
        assert_eq!(availability.binary, Some(good.clone()));

        let capabilities = adapter.capabilities(Some(dir.path())).await;
        assert_eq!(capabilities.agent, AgentKind::Opencode);
        assert!(capabilities.available);
        assert_eq!(capabilities.models.len(), 1);
        assert_eq!(capabilities.models[0].id, None);
        assert!(capabilities.models[0].is_default);
        assert_eq!(capabilities.efforts.len(), 1);
        assert_eq!(capabilities.efforts[0].id, None);
        assert_eq!(factory.starts.load(Ordering::SeqCst), 0);

        let missing = test_adapter_with_script(
            factory.clone(),
            &dir.path().join("missing-opencode"),
            Duration::from_millis(50),
        );
        let availability = missing.availability().await;
        assert!(!availability.available);
        assert!(
            availability
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("missing-opencode"))
        );

        let bad = write_probe_script(dir.path(), "bad-opencode", false);
        let bad_adapter =
            test_adapter_with_script(factory.clone(), &bad, Duration::from_millis(50));
        let availability = bad_adapter.availability().await;
        assert!(!availability.available);
        assert!(
            availability
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("acp --help"))
        );
        assert_eq!(factory.starts.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn start_run_streams_events_applies_config_and_encodes_image_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let image_path = dir.path().join("image.png");
        std::fs::write(&image_path, b"hi").unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(
            init_response(true, true, true),
            "ses_new",
            Some(sample_config_options()),
            tx,
        );
        agent.add_script(
            "ses_new",
            PromptScript::EndTurn {
                updates: vec![
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "hello" }
                    }),
                    json!({
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": "thinking" }
                    }),
                    json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": "call_1",
                        "title": "Run ls",
                        "kind": "execute",
                        "status": "pending",
                        "rawInput": { "command": "ls" }
                    }),
                    json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "call_1",
                        "status": "completed",
                        "content": [{
                            "type": "content",
                            "content": { "type": "text", "text": "ok" }
                        }]
                    }),
                    json!({
                        "sessionUpdate": "usage_update",
                        "used": 100,
                        "size": 200000,
                        "cost": { "amount": 0.25, "currency": "USD" }
                    }),
                ],
            },
        );
        let factory = FakeFactory::new(agent.clone());
        let adapter = Arc::new(test_adapter_with_script(
            factory.clone(),
            &script,
            Duration::from_millis(50),
        ));
        let registry = AgentRegistry::new();
        let adapter_dyn: Arc<dyn AgentAdapter> = adapter.clone();
        registry.register(adapter_dyn);

        let mut request = test_request(&cwd);
        request.prompt = "user prompt".into();
        request.model = Some("p/m2".into());
        request.effort = Some("high".into());
        request.images = vec![image_path.to_string_lossy().into_owned()];
        request.bot_open_id = Some("ou_bot".into());
        request.bot_name = Some("助手".into());

        let mut process = registry
            .start_run(request.clone())
            .await
            .expect("registry start run");
        let events = collect_until_terminal(&mut process).await;

        assert_eq!(
            events.first(),
            Some(&AgentEvent::System {
                session_id: Some("ses_new".into()),
                thread_id: None,
                cwd: Some(cwd.to_string_lossy().into_owned()),
                model: Some("p/m2".into()),
            })
        );
        assert_eq!(event_text(&events), "hello");
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::Thinking { delta } if delta == "thinking"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolUse { id, name, .. } if id == "call_1" && name == "Shell"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolResult { id, output, is_error }
                if id == "call_1" && output == "ok" && !is_error
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::Usage { input_tokens, cost_usd, .. }
                if *input_tokens == Some(100) && *cost_usd == Some(0.25)
        )));
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Done {
                session_id: Some(id),
                termination_reason: TerminationReason::Normal,
                ..
            }) if id == "ses_new"
        ));

        {
            let calls = calls(&agent);
            assert_eq!(calls.new_cwds, vec![cwd.to_string_lossy().into_owned()]);
            assert_eq!(calls.resumed.len(), 0);
            assert_eq!(calls.loaded.len(), 0);
            assert_eq!(calls.set_configs.len(), 2);
            assert_eq!(calls.set_configs[0].0, "ses_new");
            assert_eq!(calls.set_configs[0].1, "model");
            assert!(calls.set_configs[0].2.to_string().contains("p/m2"));
            assert_eq!(calls.set_configs[1].1, "effort");
            assert!(calls.set_configs[1].2.to_string().contains("high"));
            assert_eq!(calls.prompts.len(), 1);
            let blocks = calls.prompts[0].1.as_array().expect("prompt blocks");
            assert_eq!(blocks.len(), 2);
            assert_eq!(blocks[0]["type"], "text");
            let expected_text = format!(
                "{}\n\nuser prompt",
                build_bridge_system_prompt(Some(&BridgePromptContext {
                    bot_open_id: Some("ou_bot".into()),
                    bot_name: Some("助手".into()),
                }))
            );
            assert_eq!(blocks[0]["text"], expected_text);
            assert_eq!(
                blocks[1],
                json!({ "type": "image", "data": "aGk=", "mimeType": "image/png" })
            );
            let initialize = calls
                .initialize_request
                .as_ref()
                .expect("initialize request");
            assert_eq!(initialize["protocolVersion"], 1);
            assert_eq!(
                initialize["clientCapabilities"]["elicitation"]["form"],
                json!({})
            );
            assert!(
                initialize["clientCapabilities"]["elicitation"]
                    .get("url")
                    .is_none()
            );
            assert_eq!(initialize["clientCapabilities"]["terminal"], json!(false));
            assert_eq!(
                initialize["clientCapabilities"]["fs"]["readTextFile"],
                json!(false)
            );
            assert_eq!(
                initialize["clientCapabilities"]["fs"]["writeTextFile"],
                json!(false)
            );
            assert_eq!(
                initialize["clientCapabilities"]["auth"]["terminal"],
                json!(false)
            );
        }

        let capabilities = adapter.capabilities(Some(&cwd)).await;
        assert!(capabilities.available);
        assert_eq!(
            capabilities
                .models
                .iter()
                .filter_map(|option| option.id.as_deref())
                .collect::<Vec<_>>(),
            vec!["p/m1", "p/m2"]
        );
        assert_eq!(
            capabilities
                .efforts
                .iter()
                .filter_map(|option| option.id.as_deref())
                .collect::<Vec<_>>(),
            vec!["low", "high"]
        );
        // The prompt still consumed the fake image path.
        let _ = image_path;
        assert_eq!(factory.starts.load(Ordering::SeqCst), 1);

        let runtime_handle = {
            let guard = adapter.inner.runtime.lock().await;
            guard.as_ref().expect("runtime slot").runtime.clone()
        };
        registry.close_all().await;
        assert!(runtime_handle.is_closed());
        assert!(adapter.inner.runtime.lock().await.is_none());
        adapter.close().await.expect("idempotent close");
        assert!(adapter.inner.sessions.lock().unwrap().is_empty());
        assert!(adapter.inner.project_configs.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn image_capability_disabled_falls_back_to_path_text() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let image_path = dir.path().join("image.png");
        std::fs::write(&image_path, b"hi").unwrap();
        let image_path_text = image_path.to_string_lossy().into_owned();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, false, false), "ses_text", None, tx);
        agent.add_script(
            "ses_text",
            PromptScript::EndTurn {
                updates: vec![text_chunk_update("done")],
            },
        );
        let factory = FakeFactory::new(agent.clone());
        let adapter = test_adapter_with_script(factory, &script, Duration::from_millis(50));
        let mut request = test_request(&cwd);
        request.prompt = "see".into();
        request.images = vec![image_path_text.clone()];
        let mut process = adapter.start_run(request).await.expect("start run");
        let events = collect_until_terminal(&mut process).await;
        assert_eq!(event_text(&events), "done");
        let blocks = calls(&agent).prompts[0].1.as_array().unwrap().clone();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "text");
        let text = blocks[0]["text"].as_str().unwrap();
        let expected = format!(
            "{}\n\nsee\n\nImages:\n- {}\n",
            build_bridge_system_prompt(Some(&BridgePromptContext::default())),
            image_path_text
        );
        assert_eq!(text, expected);
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn prompt_remote_auth_error_is_actionable() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, false), "ses_auth", None, tx);
        agent.add_script(
            "ses_auth",
            PromptScript::RemoteError {
                code: -32000,
                message: "auth_required".into(),
            },
        );
        let factory = FakeFactory::new(agent);
        let adapter = test_adapter_with_script(factory, &script, Duration::from_millis(50));
        let mut process = adapter
            .start_run(test_request(&cwd))
            .await
            .expect("start run");
        let events = collect_until_terminal(&mut process).await;
        assert_eq!(terminal_reason(&events), Some(TerminationReason::Failed));
        let message = error_message(&events).expect("error message");
        assert!(message.contains("opencode auth login"), "{message}");
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn resumes_reuses_loaded_sessions_and_uses_load_when_resume_is_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let cwd_text = cwd.to_string_lossy().into_owned();

        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "unused", None, tx);
        agent.add_script(
            "ses_resume",
            PromptScript::EndTurn {
                updates: vec![text_chunk_update("first")],
            },
        );
        agent.add_script(
            "ses_resume",
            PromptScript::EndTurn {
                updates: vec![text_chunk_update("second")],
            },
        );
        let factory = FakeFactory::new(agent.clone());
        let adapter = test_adapter_with_script(factory.clone(), &script, Duration::from_millis(50));
        let mut request = test_request(&cwd);
        request.session_id = Some("ses_resume".into());
        let mut first = adapter.start_run(request.clone()).await.expect("first run");
        let events = collect_until_terminal(&mut first).await;
        assert_eq!(event_text(&events), "first");
        let mut second = adapter
            .start_run(request.clone())
            .await
            .expect("second run");
        let events = collect_until_terminal(&mut second).await;
        assert_eq!(event_text(&events), "second");
        {
            let calls = calls(&agent);
            assert_eq!(calls.resumed, vec![("ses_resume".into(), cwd_text.clone())]);
            assert_eq!(calls.loaded.len(), 0);
            assert_eq!(calls.prompts.len(), 2);
        }
        adapter.close().await.expect("close");

        let (tx, _rx) = mpsc::unbounded_channel();
        let load_agent = FakeAgent::new(init_response(false, false, true), "unused", None, tx);
        load_agent.add_script(
            "ses_load",
            PromptScript::EndTurn {
                updates: vec![text_chunk_update("loaded")],
            },
        );
        let load_factory = FakeFactory::new(load_agent.clone());
        let load_adapter =
            test_adapter_with_script(load_factory, &script, Duration::from_millis(50));
        let mut request = test_request(&cwd);
        request.session_id = Some("ses_load".into());
        let mut process = load_adapter.start_run(request).await.expect("load run");
        let events = collect_until_terminal(&mut process).await;
        assert_eq!(event_text(&events), "loaded");
        {
            let calls = calls(&load_agent);
            assert_eq!(calls.loaded, vec![("ses_load".into(), cwd_text.clone())]);
            assert_eq!(calls.resumed.len(), 0);
        }
        load_adapter.close().await.expect("close");

        let (tx, _rx) = mpsc::unbounded_channel();
        let no_restore_agent =
            FakeAgent::new(init_response(false, false, false), "unused", None, tx);
        let no_restore_factory = FakeFactory::new(no_restore_agent);
        let no_restore_adapter =
            test_adapter_with_script(no_restore_factory, &script, Duration::from_millis(50));
        let mut request = test_request(&cwd);
        request.session_id = Some("ses_missing".into());
        let err = no_restore_adapter
            .start_run(request)
            .await
            .err()
            .expect("restore unsupported")
            .to_string();
        assert!(err.contains("无法恢复"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn duplicate_active_prompt_is_rejected_and_cancel_keeps_shared_process() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "unused", None, tx);
        agent.add_script(
            "ses_busy",
            PromptScript::WaitCancel {
                updates: vec![text_chunk_update("working")],
            },
        );
        agent.add_script(
            "ses_busy",
            PromptScript::EndTurn {
                updates: vec![text_chunk_update("after")],
            },
        );
        let factory = FakeFactory::new(agent.clone());
        let adapter = test_adapter_with_script(factory.clone(), &script, Duration::from_secs(2));
        let mut request = test_request(&cwd);
        request.session_id = Some("ses_busy".into());
        let mut first = adapter.start_run(request.clone()).await.expect("first run");
        wait_prompt_started(&mut rx, "ses_busy").await;

        let err = adapter
            .start_run(request.clone())
            .await
            .err()
            .expect("duplicate active prompt")
            .to_string();
        assert!(err.contains("已有正在运行"), "{err}");
        assert_eq!(calls(&agent).prompts.len(), 1);

        first.kill().await;
        let events = collect_until_terminal(&mut first).await;
        assert!(events.iter().any(|event| {
            matches!(
                event,
                AgentEvent::Done {
                    session_id: Some(id),
                    termination_reason: TerminationReason::Interrupted,
                    ..
                } if id == "ses_busy"
            )
        }));
        {
            let calls = calls(&agent);
            assert!(
                calls
                    .notifications
                    .iter()
                    .any(|(method, params)| method == "session/cancel"
                        && params.get("sessionId").and_then(Value::as_str) == Some("ses_busy"))
            );
        }
        let runtime_alive = {
            let guard = adapter.inner.runtime.lock().await;
            guard.as_ref().is_some_and(|slot| slot.runtime.is_alive())
        };
        assert!(
            runtime_alive,
            "normal cancel must not kill the shared process"
        );

        let mut third = adapter.start_run(request).await.expect("after cancel");
        let events = collect_until_terminal(&mut third).await;
        assert_eq!(event_text(&events), "after");
        assert_eq!(calls(&agent).prompts.len(), 2);
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn cancel_grace_timeout_drops_prompt_without_killing_process() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "unused", None, tx);
        agent.add_script("ses_hang", PromptScript::Hang);
        agent.add_script(
            "ses_ok",
            PromptScript::EndTurn {
                updates: vec![text_chunk_update("ok")],
            },
        );
        let factory = FakeFactory::new(agent.clone());
        let adapter =
            test_adapter_with_script(factory.clone(), &script, Duration::from_millis(100));
        let mut request = test_request(&cwd);
        request.session_id = Some("ses_hang".into());
        let mut hanging = adapter.start_run(request).await.expect("hanging run");
        wait_prompt_started(&mut rx, "ses_hang").await;

        let started = tokio::time::Instant::now();
        hanging.kill().await;
        assert!(started.elapsed() >= Duration::from_millis(90));
        let events = collect_until_terminal(&mut hanging).await;
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::Done {
                session_id: Some(id),
                termination_reason: TerminationReason::Interrupted,
                ..
            } if id == "ses_hang"
        )));
        let notifications = calls(&agent).notifications.clone();
        assert!(
            notifications
                .iter()
                .any(|(method, _)| method == "session/cancel")
        );
        // Dropping the prompt request future makes the SDK notify the agent
        // with $/cancel_request (delivered to the untyped handler here).
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            calls(&agent)
                .notifications
                .iter()
                .any(|(method, _)| method == "$/cancel_request"),
            "notifications: {:?}",
            calls(&agent).notifications
        );
        let runtime_alive = {
            let guard = adapter.inner.runtime.lock().await;
            guard.as_ref().is_some_and(|slot| slot.runtime.is_alive())
        };
        assert!(
            runtime_alive,
            "cancel timeout must not kill the shared process"
        );

        let mut ok_request = test_request(&cwd);
        ok_request.session_id = Some("ses_ok".into());
        let mut ok_process = adapter.start_run(ok_request).await.expect("second session");
        let events = collect_until_terminal(&mut ok_process).await;
        assert_eq!(event_text(&events), "ok");
        assert_eq!(factory.starts.load(Ordering::SeqCst), 1);
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_sessions_are_isolated_and_ignore_other_session_updates() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let barrier = Arc::new(Barrier::new(2));
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "unused", None, tx);
        agent.add_script(
            "ses_a",
            PromptScript::BarrierEndTurn {
                barrier: Arc::clone(&barrier),
                text: "alpha".into(),
                other: Some(("ses_unrelated".into(), "other".into())),
            },
        );
        agent.add_script(
            "ses_b",
            PromptScript::BarrierEndTurn {
                barrier,
                text: "beta".into(),
                other: None,
            },
        );
        let factory = FakeFactory::new(agent.clone());
        let adapter = test_adapter_with_script(factory, &script, Duration::from_millis(50));
        let mut request_a = test_request(&cwd);
        request_a.session_id = Some("ses_a".into());
        let mut request_b = test_request(&cwd);
        request_b.session_id = Some("ses_b".into());
        let mut run_a = adapter.start_run(request_a).await.expect("run a");
        let mut run_b = adapter.start_run(request_b).await.expect("run b");

        let (events_a, events_b) = tokio::join!(
            collect_until_terminal(&mut run_a),
            collect_until_terminal(&mut run_b)
        );
        assert_eq!(event_text(&events_a), "alpha");
        assert_eq!(event_text(&events_b), "beta");
        assert!(!event_text(&events_a).contains("other"));
        assert!(!event_text(&events_b).contains("other"));
        assert!(events_a.iter().any(|event| matches!(
            event,
            AgentEvent::Done {
                session_id: Some(id),
                termination_reason: TerminationReason::Normal,
                ..
            } if id == "ses_a"
        )));
        assert!(events_b.iter().any(|event| matches!(
            event,
            AgentEvent::Done {
                session_id: Some(id),
                termination_reason: TerminationReason::Normal,
                ..
            } if id == "ses_b"
        )));
        assert_eq!(calls(&agent).prompts.len(), 2);
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn process_crash_fails_all_active_runs_and_next_run_restarts_lazily() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "unused", None, tx);
        agent.add_script("ses_a", PromptScript::Hang);
        agent.add_script(
            "ses_a",
            PromptScript::EndTurn {
                updates: vec![text_chunk_update("recovered")],
            },
        );
        agent.add_script("ses_b", PromptScript::Hang);
        let factory = FakeFactory::new(agent.clone());
        let adapter = test_adapter_with_script(factory.clone(), &script, Duration::from_millis(50));
        let mut request_a = test_request(&cwd);
        request_a.session_id = Some("ses_a".into());
        let mut request_b = test_request(&cwd);
        request_b.session_id = Some("ses_b".into());
        let mut run_a = adapter.start_run(request_a.clone()).await.expect("run a");
        wait_prompt_started(&mut rx, "ses_a").await;
        let mut run_b = adapter.start_run(request_b).await.expect("run b");
        wait_prompt_started(&mut rx, "ses_b").await;

        factory.crash_agent();

        let (events_a, events_b) = tokio::join!(
            collect_until_terminal(&mut run_a),
            collect_until_terminal(&mut run_b)
        );
        assert_eq!(terminal_reason(&events_a), Some(TerminationReason::Failed));
        assert_eq!(terminal_reason(&events_b), Some(TerminationReason::Failed));
        let message_a = error_message(&events_a).expect("error message a");
        let message_b = error_message(&events_b).expect("error message b");
        assert!(
            message_a.contains("OpenCode") || message_a.contains("ACP"),
            "{message_a}"
        );
        assert!(
            message_b.contains("OpenCode") || message_b.contains("ACP"),
            "{message_b}"
        );

        let mut recovered = adapter.start_run(request_a).await.expect("recovered run");
        let events = collect_until_terminal(&mut recovered).await;
        assert_eq!(event_text(&events), "recovered");
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::Done {
                session_id: Some(id),
                termination_reason: TerminationReason::Normal,
                ..
            } if id == "ses_a"
        )));
        assert_eq!(factory.starts.load(Ordering::SeqCst), 2);
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn startup_failures_and_protocol_mismatch_are_actionable_and_recoverable() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "ses_new", None, tx);
        agent.add_script(
            "ses_new",
            PromptScript::EndTurn {
                updates: vec![text_chunk_update("ok")],
            },
        );
        let factory = FakeFactory::new(agent);
        let adapter = test_adapter_with_script(factory.clone(), &script, Duration::from_millis(50));
        factory.set_fail_next(true);
        let err = adapter
            .start_run(test_request(&cwd))
            .await
            .err()
            .expect("spawn failure")
            .to_string();
        assert!(err.contains("无法启动 OpenCode ACP"), "{err}");
        assert!(err.contains("OPENCODE_BIN"), "{err}");
        assert_eq!(factory.starts.load(Ordering::SeqCst), 1);
        assert!(adapter.inner.runtime.lock().await.is_none());

        let mut recovered = adapter
            .start_run(test_request(&cwd))
            .await
            .expect("retry after spawn failure");
        let events = collect_until_terminal(&mut recovered).await;
        assert_eq!(event_text(&events), "ok");
        assert_eq!(factory.starts.load(Ordering::SeqCst), 2);
        adapter.close().await.expect("close");

        // Protocol version mismatch is rejected during initialize (the SDK
        // normalizes responses from in-process SDK agents, so simulate the
        // raw-protocol error surfaced by AcpRuntime::initialize).
        let (tx, _rx) = mpsc::unbounded_channel();
        let bad_agent = FakeAgent::new(init_response(false, true, true), "ses_bad", None, tx);
        let bad_factory = FakeFactory::new(bad_agent);
        let bad_adapter =
            test_adapter_with_script(bad_factory.clone(), &script, Duration::from_millis(50));
        bad_factory.set_protocol_fail_next(true);
        let err = bad_adapter
            .start_run(test_request(&cwd))
            .await
            .err()
            .expect("protocol mismatch")
            .to_string();
        assert!(err.contains("ACP"), "{err}");
        assert!(err.contains("protocol") || err.contains("协议"), "{err}");
        assert_eq!(bad_factory.starts.load(Ordering::SeqCst), 1);
        assert!(bad_adapter.inner.runtime.lock().await.is_none());
    }

    use std::sync::atomic::AtomicUsize;

    use larkline_kernel::domain::acp::ToolKind;

    fn permission_gate_script() -> PromptScript {
        let request = json!({
            "sessionId": "ses_new",
            "toolCall": {
                "toolCallId": "call_1",
                "title": "Run command",
                "kind": "execute",
                "status": "pending",
                "rawInput": { "command": "echo hi" }
            },
            "options": [
                { "optionId": "opt_allow", "name": "Allow once", "kind": "allow_once" },
                { "optionId": "opt_deny", "name": "Reject once", "kind": "reject_once" }
            ]
        });
        PromptScript::PermissionGate {
            request,
            before_updates: vec![text_chunk_update("before-permission")],
            while_pending_updates: vec![text_chunk_update("while-permission-pending")],
            after_updates: vec![text_chunk_update("after-permission")],
        }
    }

    struct WaitingInteractionHandler {
        seen: Arc<StdMutex<Option<(crate::acp_interaction::AcpRunContext, PermissionRequest)>>>,
        release: Arc<tokio::sync::Notify>,
        cancelled: Arc<AtomicUsize>,
        option_id: String,
    }

    #[async_trait]
    impl crate::acp_interaction::AcpInteractionHandler for WaitingInteractionHandler {
        async fn request_permission(
            &self,
            ctx: &crate::acp_interaction::AcpRunContext,
            request: PermissionRequest,
        ) -> larkline_kernel::domain::acp::PermissionOutcome {
            *self.seen.lock().unwrap() = Some((ctx.clone(), request));
            self.release.notified().await;
            larkline_kernel::domain::acp::PermissionOutcome::Selected {
                option_id: self.option_id.clone(),
            }
        }

        async fn cancel_run(&self, _ctx: &crate::acp_interaction::AcpRunContext) {
            self.cancelled.fetch_add(1, Ordering::SeqCst);
        }
    }

    async fn next_events_with_timeout(
        process: &mut AgentProcess,
        timeout: Duration,
    ) -> Vec<AgentEvent> {
        tokio::time::timeout(timeout, process.next_events())
            .await
            .expect("agent event timed out")
            .expect("agent event stream closed unexpectedly")
    }

    async fn collect_rest_until_terminal(process: &mut AgentProcess, events: &mut Vec<AgentEvent>) {
        loop {
            let batch = next_events_with_timeout(process, Duration::from_secs(2)).await;
            let terminal = batch
                .iter()
                .any(|event| matches!(event, AgentEvent::Done { .. } | AgentEvent::Error { .. }));
            events.extend(batch);
            if terminal {
                break;
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn permission_handler_receives_context_and_updates_stream_while_pending() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "ses_new", None, tx);
        agent.add_script("ses_new", permission_gate_script());
        let factory = FakeFactory::new(agent.clone());
        let adapter = test_adapter_with_script(factory.clone(), &script, Duration::from_millis(50));

        let seen = Arc::new(StdMutex::new(None));
        let release = Arc::new(tokio::sync::Notify::new());
        let cancelled = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(WaitingInteractionHandler {
            seen: Arc::clone(&seen),
            release: Arc::clone(&release),
            cancelled: Arc::clone(&cancelled),
            option_id: "opt_allow".into(),
        });
        let ctx = crate::acp_interaction::AcpRunContext {
            scope: "oc_chat".into(),
            chat_id: "oc_chat".into(),
            source_message_id: Some("om_1".into()),
            run_id: 9,
            operator: "ou_user".into(),
            agent_name: "OpenCode".into(),
            cwd: cwd.clone(),
            reply_in_thread: false,
            access: AccessMode::Workspace,
        };
        let mut request = test_request(&cwd);
        request.permissions = RunPermissions {
            default_access: AccessMode::Workspace,
            max_access: AccessMode::Workspace,
            claude_permission_mode: None,
        };
        request.acp_interaction = Some(AcpRunInteraction {
            ctx: ctx.clone(),
            handler: handler.clone(),
        });
        let mut process = adapter.start_run(request).await.expect("start run");

        let mut events = Vec::new();
        let mut saw_before = false;
        let mut saw_while_pending = false;
        let mut saw_pending = false;
        let mut pending_request_id = None;
        while !(saw_before && saw_while_pending && saw_pending) {
            let batch = next_events_with_timeout(&mut process, Duration::from_secs(2)).await;
            for event in batch {
                match &event {
                    AgentEvent::Text { delta } if delta == "before-permission" => saw_before = true,
                    AgentEvent::Text { delta } if delta == "while-permission-pending" => {
                        saw_while_pending = true
                    }
                    AgentEvent::InteractionPending { request_id } => {
                        saw_pending = true;
                        pending_request_id = Some(request_id.clone());
                    }
                    _ => {}
                }
                events.push(event);
            }
        }
        // The handler is still waiting on external input while updates flowed.
        assert!(
            tokio::time::timeout(Duration::from_millis(20), process.next_events())
                .await
                .is_err()
        );
        let recorded = seen.lock().unwrap().clone().expect("handler saw request");
        assert_eq!(recorded.0, ctx);
        assert_eq!(recorded.1.session_id, "ses_new");
        assert_eq!(recorded.1.options.len(), 2);
        assert_eq!(recorded.1.tool_call.fields.kind, Some(ToolKind::Execute));
        assert_eq!(
            recorded.1.tool_call.fields.title.as_deref(),
            Some("Run command")
        );
        assert!(!recorded.1.request_id.is_empty());

        release.notify_one();
        collect_rest_until_terminal(&mut process, &mut events).await;
        assert_eq!(
            event_text(&events),
            "before-permissionwhile-permission-pendingafter-permission"
        );
        let pending_index = events
            .iter()
            .position(|event| matches!(event, AgentEvent::InteractionPending { request_id } if Some(request_id) == pending_request_id.as_ref()))
            .expect("pending event");
        let resolved_index = events
            .iter()
            .position(|event| matches!(event, AgentEvent::InteractionResolved { request_id } if Some(request_id) == pending_request_id.as_ref()))
            .expect("resolved event");
        assert!(pending_index < resolved_index);
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::Done {
                termination_reason: TerminationReason::Normal,
                ..
            }
        )));
        {
            let calls = calls(&agent);
            let response = calls
                .permission_responses
                .first()
                .expect("agent received permission response");
            assert_eq!(response["outcome"]["outcome"], "selected");
            assert_eq!(response["outcome"]["optionId"], "opt_allow");
        }
        assert!(cancelled.load(Ordering::SeqCst) >= 1);
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn headless_run_auto_decides_by_policy_without_a_handler() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "ses_new", None, tx);
        agent.add_script("ses_new", permission_gate_script());
        let factory = FakeFactory::new(agent.clone());
        let adapter = test_adapter_with_script(factory.clone(), &script, Duration::from_millis(50));

        let mut request = test_request(&cwd);
        request.permissions = RunPermissions {
            default_access: AccessMode::ReadOnly,
            max_access: AccessMode::ReadOnly,
            claude_permission_mode: None,
        };
        request.acp_interaction = None;
        let mut process = adapter
            .start_run(request)
            .await
            .expect("start headless run");
        let mut events = Vec::new();
        collect_rest_until_terminal(&mut process, &mut events).await;
        assert_eq!(
            event_text(&events),
            "before-permissionwhile-permission-pendingafter-permission"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::InteractionPending { .. }))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::InteractionResolved { .. }))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::PermissionRequest { .. }))
        );
        let response = {
            let calls = calls(&agent);
            calls
                .permission_responses
                .first()
                .expect("headless agent received permission response")
                .clone()
        };
        assert_eq!(response["outcome"]["outcome"], "selected");
        assert_eq!(response["outcome"]["optionId"], "opt_deny");
        adapter.close().await.expect("close");
    }

    struct CancelAwareHandler {
        seen: Arc<StdMutex<bool>>,
        release: Arc<tokio::sync::Notify>,
        cancelled: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl crate::acp_interaction::AcpInteractionHandler for CancelAwareHandler {
        async fn request_permission(
            &self,
            _ctx: &crate::acp_interaction::AcpRunContext,
            _request: PermissionRequest,
        ) -> larkline_kernel::domain::acp::PermissionOutcome {
            *self.seen.lock().unwrap() = true;
            self.release.notified().await;
            larkline_kernel::domain::acp::PermissionOutcome::Cancelled
        }

        async fn cancel_run(&self, _ctx: &crate::acp_interaction::AcpRunContext) {
            self.cancelled.fetch_add(1, Ordering::SeqCst);
            self.release.notify_one();
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn process_crash_cancels_a_pending_interaction() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "ses_new", None, tx);
        agent.add_script("ses_new", permission_gate_script());
        let factory = FakeFactory::new(agent);
        let adapter = test_adapter_with_script(factory.clone(), &script, Duration::from_millis(50));

        let seen = Arc::new(StdMutex::new(false));
        let release = Arc::new(tokio::sync::Notify::new());
        let cancelled = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(CancelAwareHandler {
            seen: Arc::clone(&seen),
            release: Arc::clone(&release),
            cancelled: Arc::clone(&cancelled),
        });
        let ctx = crate::acp_interaction::AcpRunContext {
            scope: "oc_chat".into(),
            chat_id: "oc_chat".into(),
            source_message_id: None,
            run_id: 10,
            operator: "ou_user".into(),
            agent_name: "OpenCode".into(),
            cwd: cwd.clone(),
            reply_in_thread: false,
            access: AccessMode::Workspace,
        };
        let mut request = test_request(&cwd);
        request.permissions = RunPermissions {
            default_access: AccessMode::Workspace,
            max_access: AccessMode::Workspace,
            claude_permission_mode: None,
        };
        request.acp_interaction = Some(AcpRunInteraction {
            ctx,
            handler: handler.clone(),
        });
        let mut process = adapter.start_run(request).await.expect("start run");
        loop {
            let batch = next_events_with_timeout(&mut process, Duration::from_secs(2)).await;
            if batch
                .iter()
                .any(|event| matches!(event, AgentEvent::InteractionPending { .. }))
            {
                break;
            }
        }
        assert!(*seen.lock().unwrap());
        factory.crash_agent();
        let mut events = Vec::new();
        collect_rest_until_terminal(&mut process, &mut events).await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::Error { .. }))
        );
        assert_eq!(cancelled.load(Ordering::SeqCst), 1);
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn killing_a_run_cancels_a_pending_interaction() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "ses_new", None, tx);
        agent.add_script("ses_new", permission_gate_script());
        let factory = FakeFactory::new(agent);
        let adapter = test_adapter_with_script(factory.clone(), &script, Duration::from_millis(50));
        let seen = Arc::new(StdMutex::new(false));
        let release = Arc::new(tokio::sync::Notify::new());
        let cancelled = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(CancelAwareHandler {
            seen: Arc::clone(&seen),
            release: Arc::clone(&release),
            cancelled: Arc::clone(&cancelled),
        });
        let ctx = crate::acp_interaction::AcpRunContext {
            scope: "oc_chat".into(),
            chat_id: "oc_chat".into(),
            source_message_id: None,
            run_id: 11,
            operator: "ou_user".into(),
            agent_name: "OpenCode".into(),
            cwd: cwd.clone(),
            reply_in_thread: false,
            access: AccessMode::Workspace,
        };
        let mut request = test_request(&cwd);
        request.permissions = RunPermissions {
            default_access: AccessMode::Workspace,
            max_access: AccessMode::Workspace,
            claude_permission_mode: None,
        };
        request.acp_interaction = Some(AcpRunInteraction { ctx, handler });
        let mut process = adapter.start_run(request).await.expect("start run");
        loop {
            let batch = next_events_with_timeout(&mut process, Duration::from_secs(2)).await;
            if batch
                .iter()
                .any(|event| matches!(event, AgentEvent::InteractionPending { .. }))
            {
                break;
            }
        }
        assert!(*seen.lock().unwrap());
        process.kill().await;
        assert_eq!(cancelled.load(Ordering::SeqCst), 1);
        adapter.close().await.expect("close");
    }

    fn elicitation_schema_fixture() -> Value {
        json!({
            "type": "object",
            "properties": {
                "choice": { "type": "string", "title": "Choice", "enum": ["a", "b"] }
            },
            "required": ["choice"]
        })
    }

    fn elicitation_gate_script(schema: Value) -> PromptScript {
        PromptScript::ElicitationGate {
            request: json!({
                "sessionId": "ses_new",
                "toolCallId": "call_1",
                "mode": "form",
                "message": "Pick one",
                "requestedSchema": schema
            }),
            before_updates: vec![text_chunk_update("before-elicitation")],
            while_pending_updates: vec![text_chunk_update("while-elicitation-pending")],
            after_updates: vec![text_chunk_update("after-elicitation")],
        }
    }

    struct WaitingElicitationHandler {
        seen: Arc<StdMutex<Option<(crate::acp_interaction::AcpRunContext, ElicitationRequest)>>>,
        release: Arc<tokio::sync::Notify>,
        outcome: StdMutex<Option<larkline_kernel::domain::acp::ElicitationOutcome>>,
        cancelled: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl crate::acp_interaction::AcpInteractionHandler for WaitingElicitationHandler {
        async fn request_permission(
            &self,
            _ctx: &crate::acp_interaction::AcpRunContext,
            _request: PermissionRequest,
        ) -> larkline_kernel::domain::acp::PermissionOutcome {
            larkline_kernel::domain::acp::PermissionOutcome::Cancelled
        }

        async fn create_elicitation(
            &self,
            ctx: &crate::acp_interaction::AcpRunContext,
            request: ElicitationRequest,
        ) -> larkline_kernel::domain::acp::ElicitationOutcome {
            *self.seen.lock().unwrap() = Some((ctx.clone(), request));
            self.release.notified().await;
            self.outcome
                .lock()
                .unwrap()
                .take()
                .unwrap_or(larkline_kernel::domain::acp::ElicitationOutcome::Cancel)
        }

        async fn cancel_run(&self, _ctx: &crate::acp_interaction::AcpRunContext) {
            self.cancelled.fetch_add(1, Ordering::SeqCst);
            self.release.notify_one();
        }
    }

    struct CountingElicitationHandler {
        called: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl crate::acp_interaction::AcpInteractionHandler for CountingElicitationHandler {
        async fn request_permission(
            &self,
            _ctx: &crate::acp_interaction::AcpRunContext,
            _request: PermissionRequest,
        ) -> larkline_kernel::domain::acp::PermissionOutcome {
            larkline_kernel::domain::acp::PermissionOutcome::Cancelled
        }

        async fn create_elicitation(
            &self,
            _ctx: &crate::acp_interaction::AcpRunContext,
            _request: ElicitationRequest,
        ) -> larkline_kernel::domain::acp::ElicitationOutcome {
            self.called.fetch_add(1, Ordering::SeqCst);
            larkline_kernel::domain::acp::ElicitationOutcome::Cancel
        }

        async fn cancel_run(&self, _ctx: &crate::acp_interaction::AcpRunContext) {}
    }

    fn elicitation_ctx(cwd: &Path) -> crate::acp_interaction::AcpRunContext {
        crate::acp_interaction::AcpRunContext {
            scope: "oc_chat".into(),
            chat_id: "oc_chat".into(),
            source_message_id: None,
            run_id: 13,
            operator: "ou_user".into(),
            agent_name: "OpenCode".into(),
            cwd: cwd.to_path_buf(),
            reply_in_thread: false,
            access: AccessMode::Workspace,
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn elicitation_handler_receives_form_streams_updates_and_sdk_responder_accepts() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "ses_new", None, tx);
        agent.add_script(
            "ses_new",
            elicitation_gate_script(elicitation_schema_fixture()),
        );
        let factory = FakeFactory::new(agent.clone());
        let adapter = test_adapter_with_script(factory, &script, Duration::from_millis(50));
        let seen = Arc::new(StdMutex::new(None));
        let release = Arc::new(tokio::sync::Notify::new());
        let cancelled = Arc::new(AtomicUsize::new(0));
        let accepted = larkline_kernel::domain::acp::ElicitationOutcome::Accept {
            content: BTreeMap::from([(
                "choice".to_string(),
                larkline_kernel::domain::acp::ElicitationContentValue::String("a".to_string()),
            )]),
        };
        let handler = Arc::new(WaitingElicitationHandler {
            seen: Arc::clone(&seen),
            release: Arc::clone(&release),
            outcome: StdMutex::new(Some(accepted)),
            cancelled,
        });
        let mut request = test_request(&cwd);
        request.acp_interaction = Some(AcpRunInteraction {
            ctx: elicitation_ctx(&cwd),
            handler,
        });
        let mut process = adapter.start_run(request).await.expect("start run");
        let mut events = Vec::new();
        loop {
            let batch = next_events_with_timeout(&mut process, Duration::from_secs(2)).await;
            let pending = batch
                .iter()
                .any(|event| matches!(event, AgentEvent::InteractionPending { .. }));
            events.extend(batch);
            if pending {
                break;
            }
        }
        loop {
            if event_text(&events).contains("while-elicitation-pending") {
                break;
            }
            let batch = next_events_with_timeout(&mut process, Duration::from_secs(2)).await;
            events.extend(batch);
        }
        {
            let captured = seen.lock().unwrap();
            let (captured_ctx, captured_request) = captured.as_ref().expect("handler request");
            assert_eq!(captured_ctx.scope, "oc_chat");
            assert_eq!(captured_ctx.operator, "ou_user");
            assert_eq!(captured_request.message, "Pick one");
            assert_eq!(captured_request.tool_call_id.as_deref(), Some("call_1"));
            assert!(captured_request.request_id.starts_with("acp-"));
            let schema = serde_json::to_value(&captured_request.requested_schema).unwrap();
            assert_eq!(schema["properties"]["choice"]["enum"][0], "a");
        }
        let response_before = calls(&agent).elicitation_responses.clone();
        assert!(
            response_before.is_empty(),
            "responder must wait while the form is pending"
        );
        release.notify_one();
        collect_rest_until_terminal(&mut process, &mut events).await;
        assert_eq!(
            event_text(&events),
            "before-elicitationwhile-elicitation-pendingafter-elicitation"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::InteractionResolved { .. }))
        );
        let response = {
            let calls = calls(&agent);
            calls
                .elicitation_responses
                .first()
                .expect("agent received elicitation response")
                .clone()
        };
        assert_eq!(response["action"], "accept");
        assert_eq!(response["content"]["choice"], "a");
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn headless_elicitation_cancels_without_card_or_interaction_events() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "ses_new", None, tx);
        agent.add_script(
            "ses_new",
            elicitation_gate_script(elicitation_schema_fixture()),
        );
        let factory = FakeFactory::new(agent.clone());
        let adapter = test_adapter_with_script(factory, &script, Duration::from_millis(50));
        let mut request = test_request(&cwd);
        request.acp_interaction = None;
        let mut process = adapter.start_run(request).await.expect("start run");
        let mut events = Vec::new();
        collect_rest_until_terminal(&mut process, &mut events).await;
        assert_eq!(
            event_text(&events),
            "before-elicitationwhile-elicitation-pendingafter-elicitation"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::InteractionPending { .. }))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::InteractionResolved { .. }))
        );
        let response = {
            let calls = calls(&agent);
            calls
                .elicitation_responses
                .first()
                .expect("headless run answered elicitation")
                .clone()
        };
        assert_eq!(response["action"], "cancel");
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn unsupported_elicitation_schema_cancels_without_calling_handler() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "ses_new", None, tx);
        agent.add_script(
            "ses_new",
            elicitation_gate_script(json!({
                "type": "object",
                "properties": {}
            })),
        );
        let factory = FakeFactory::new(agent.clone());
        let adapter = test_adapter_with_script(factory, &script, Duration::from_millis(50));
        let called = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(CountingElicitationHandler {
            called: Arc::clone(&called),
        });
        let mut request = test_request(&cwd);
        request.acp_interaction = Some(AcpRunInteraction {
            ctx: elicitation_ctx(&cwd),
            handler,
        });
        let mut process = adapter.start_run(request).await.expect("start run");
        let mut events = Vec::new();
        collect_rest_until_terminal(&mut process, &mut events).await;
        assert_eq!(called.load(Ordering::SeqCst), 0);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::InteractionPending { .. }))
        );
        let response = {
            let calls = calls(&agent);
            calls
                .elicitation_responses
                .first()
                .expect("unsupported schema answered")
                .clone()
        };
        assert_eq!(response["action"], "cancel");
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn raw_unsupported_elicitation_schemas_cancel_cleanly_without_handler() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let cases = [
            (
                "typed-property-unsupported-keyword",
                json!({
                    "type": "object",
                    "properties": {
                        "choice": {
                            "type": "string",
                            "title": "Choice",
                            "enum": ["a", "b"],
                            "multiple": true
                        }
                    }
                }),
            ),
            (
                "standard-multiselect-array",
                json!({
                    "type": "object",
                    "properties": {
                        "choice": {
                            "type": "array",
                            "title": "Choice",
                            "items": { "type": "string", "enum": ["a", "b"] }
                        }
                    }
                }),
            ),
            (
                "typed-deserialization-failure",
                json!({
                    "type": "object",
                    "properties": {
                        "choice": { "title": "Choice without type" }
                    }
                }),
            ),
        ];
        for (case, schema) in cases {
            let (tx, _rx) = mpsc::unbounded_channel();
            let agent = FakeAgent::new(init_response(false, true, true), "ses_new", None, tx);
            agent.add_script("ses_new", elicitation_gate_script(schema));
            let factory = FakeFactory::new(agent.clone());
            let adapter = test_adapter_with_script(factory, &script, Duration::from_millis(50));
            let called = Arc::new(AtomicUsize::new(0));
            let handler = Arc::new(CountingElicitationHandler {
                called: Arc::clone(&called),
            });
            let mut request = test_request(&cwd);
            request.acp_interaction = Some(AcpRunInteraction {
                ctx: elicitation_ctx(&cwd),
                handler,
            });
            let mut process = adapter.start_run(request).await.expect("start run");
            let mut events = Vec::new();
            collect_rest_until_terminal(&mut process, &mut events).await;
            assert_eq!(called.load(Ordering::SeqCst), 0, "{case}");
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, AgentEvent::InteractionPending { .. })),
                "{case}"
            );
            let response = {
                let calls = calls(&agent);
                calls
                    .elicitation_responses
                    .first()
                    .unwrap_or_else(|| panic!("{case}: unsupported schema was not answered"))
                    .clone()
            };
            assert_eq!(response["action"], "cancel", "{case}: {response}");
            adapter.close().await.expect("close");
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn killing_a_run_cancels_a_pending_elicitation() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "ses_new", None, tx);
        agent.add_script(
            "ses_new",
            elicitation_gate_script(elicitation_schema_fixture()),
        );
        let factory = FakeFactory::new(agent);
        let adapter = test_adapter_with_script(factory, &script, Duration::from_millis(50));
        let seen = Arc::new(StdMutex::new(None));
        let release = Arc::new(tokio::sync::Notify::new());
        let cancelled = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(WaitingElicitationHandler {
            seen: Arc::clone(&seen),
            release: Arc::clone(&release),
            outcome: StdMutex::new(Some(
                larkline_kernel::domain::acp::ElicitationOutcome::Cancel,
            )),
            cancelled: Arc::clone(&cancelled),
        });
        let mut request = test_request(&cwd);
        request.acp_interaction = Some(AcpRunInteraction {
            ctx: elicitation_ctx(&cwd),
            handler,
        });
        let mut process = adapter.start_run(request).await.expect("start run");
        loop {
            let batch = next_events_with_timeout(&mut process, Duration::from_secs(2)).await;
            if batch
                .iter()
                .any(|event| matches!(event, AgentEvent::InteractionPending { .. }))
            {
                break;
            }
        }
        assert!(seen.lock().unwrap().is_some());
        process.kill().await;
        assert_eq!(cancelled.load(Ordering::SeqCst), 1);
        adapter.close().await.expect("close");
    }

    async fn wait_prompt_count(agent: &FakeAgent, expected: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let count = { calls(agent).prompts.len() };
            if count >= expected {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {expected} prompts (got {count})"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn wait_active_empty(adapter: &OpenCodeAdapter) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let empty = { lock(&adapter.inner.active_prompts).is_empty() };
            if empty {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for active prompt guard release"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trailing_updates_are_drained_before_terminal_result() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, false), "ses_burst", None, tx);
        for iteration in 0..10 {
            let updates = (0..12)
                .map(|index| text_chunk_update(&format!("{iteration}:{index}")))
                .collect::<Vec<_>>();
            agent.add_script("ses_burst", PromptScript::EndTurn { updates });
        }
        let factory = FakeFactory::new(agent.clone());
        let adapter = Arc::new(test_adapter_with_script(
            factory,
            &script,
            Duration::from_millis(50),
        ));
        for iteration in 0..10 {
            let mut process = adapter
                .start_run(test_request(&cwd))
                .await
                .expect("start burst run");
            let events = collect_until_terminal(&mut process).await;
            let expected = (0..12)
                .map(|index| format!("{iteration}:{index}"))
                .collect::<String>();
            assert_eq!(event_text(&events), expected, "iteration {iteration}");
            assert!(
                matches!(
                    events.last(),
                    Some(AgentEvent::Done {
                        termination_reason: TerminationReason::Normal,
                        ..
                    })
                ),
                "iteration {iteration}: missing normal Done"
            );
        }
        assert_eq!(calls(&agent).prompts.len(), 10);
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn loaded_session_reuse_rejects_different_cwd_and_releases_guard() {
        let dir = tempfile::tempdir().unwrap();
        let cwd_a = dir.path().join("project-a");
        let cwd_b = dir.path().join("project-b");
        std::fs::create_dir_all(&cwd_a).unwrap();
        std::fs::create_dir_all(&cwd_b).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "unused", None, tx);
        agent.add_script(
            "ses_cwd",
            PromptScript::EndTurn {
                updates: vec![text_chunk_update("first")],
            },
        );
        agent.add_script(
            "ses_cwd",
            PromptScript::EndTurn {
                updates: vec![text_chunk_update("again")],
            },
        );
        let factory = FakeFactory::new(agent.clone());
        let adapter = Arc::new(test_adapter_with_script(
            factory,
            &script,
            Duration::from_millis(50),
        ));

        let mut request_a = test_request(&cwd_a);
        request_a.session_id = Some("ses_cwd".into());
        let mut first = adapter
            .start_run(request_a.clone())
            .await
            .expect("first run");
        let events = collect_until_terminal(&mut first).await;
        assert_eq!(event_text(&events), "first");
        {
            let recorded = calls(&agent);
            assert_eq!(
                recorded.resumed,
                vec![("ses_cwd".into(), cwd_a.to_string_lossy().into_owned())]
            );
            assert_eq!(recorded.prompts.len(), 1);
        }

        let mut request_b = test_request(&cwd_b);
        request_b.session_id = Some("ses_cwd".into());
        let err = adapter
            .start_run(request_b)
            .await
            .err()
            .expect("different cwd must be rejected")
            .to_string();
        assert!(err.contains("ses_cwd"), "{err}");
        assert!(err.contains("不能在目录"), "{err}");
        assert!(err.contains(&cwd_a.to_string_lossy().to_string()), "{err}");
        {
            let recorded = calls(&agent);
            assert_eq!(recorded.resumed.len(), 1);
            assert_eq!(recorded.loaded.len(), 0);
            assert_eq!(recorded.prompts.len(), 1);
        }

        // The rejected start released its active-prompt reservation.
        let mut again = adapter
            .start_run(request_a)
            .await
            .expect("same cwd after rejection");
        let events = collect_until_terminal(&mut again).await;
        assert_eq!(event_text(&events), "again");
        assert_eq!(calls(&agent).prompts.len(), 2);
        adapter.close().await.expect("close");
    }

    struct DelayedCancelHandler {
        entered: Arc<Notify>,
        gate: Arc<Notify>,
        cancelled: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl crate::acp_interaction::AcpInteractionHandler for DelayedCancelHandler {
        async fn request_permission(
            &self,
            _ctx: &crate::acp_interaction::AcpRunContext,
            _request: PermissionRequest,
        ) -> larkline_kernel::domain::acp::PermissionOutcome {
            larkline_kernel::domain::acp::PermissionOutcome::Cancelled
        }

        async fn cancel_run(&self, _ctx: &crate::acp_interaction::AcpRunContext) {
            self.cancelled.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            self.gate.notified().await;
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn old_run_kill_cannot_cancel_successor_on_same_session() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "unused", None, tx);
        let release_a = Arc::new(Notify::new());
        agent.add_script(
            "ses_race",
            PromptScript::NotifyEndTurn {
                release: Arc::clone(&release_a),
                text: "first".into(),
            },
        );
        let release_b = Arc::new(Notify::new());
        agent.add_script(
            "ses_race",
            PromptScript::CancelOrEndTurn {
                release: Arc::clone(&release_b),
                text: "new".into(),
            },
        );
        let factory = FakeFactory::new(agent.clone());
        let adapter = Arc::new(test_adapter_with_script(
            factory,
            &script,
            Duration::from_millis(50),
        ));
        let entered = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let cancelled = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(DelayedCancelHandler {
            entered: Arc::clone(&entered),
            gate: Arc::clone(&gate),
            cancelled: Arc::clone(&cancelled),
        });
        let ctx = crate::acp_interaction::AcpRunContext {
            scope: "oc_chat".into(),
            chat_id: "oc_chat".into(),
            source_message_id: None,
            run_id: 21,
            operator: "ou_user".into(),
            agent_name: "OpenCode".into(),
            cwd: cwd.clone(),
            reply_in_thread: false,
            access: AccessMode::Workspace,
        };
        let mut request_a = test_request(&cwd);
        request_a.session_id = Some("ses_race".into());
        request_a.permissions = RunPermissions {
            default_access: AccessMode::Workspace,
            max_access: AccessMode::Workspace,
            claude_permission_mode: None,
        };
        request_a.acp_interaction = Some(AcpRunInteraction { ctx, handler });
        let mut process_a = adapter.start_run(request_a).await.expect("run a");
        wait_prompt_started(&mut rx, "ses_race").await;

        let kill_task = tokio::spawn(async move {
            process_a.kill().await;
            process_a
        });
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("cancel_run entered");
        assert_eq!(cancelled.load(Ordering::SeqCst), 1);

        // The old prompt finishes normally while kill is still inside
        // cancel_run. Once the old actor releases its guard, a successor run
        // can start on the same session id.
        release_a.notify_one();
        wait_active_empty(&adapter).await;
        let mut request_b = test_request(&cwd);
        request_b.session_id = Some("ses_race".into());
        let mut process_b = adapter.start_run(request_b).await.expect("run b");
        wait_prompt_count(&agent, 2).await;

        // Unblock the old kill. It must not send session/cancel now that run A
        // completed and run B owns the session.
        gate.notify_one();
        let _process_a = tokio::time::timeout(Duration::from_secs(2), kill_task)
            .await
            .expect("kill task finished")
            .expect("join kill task");
        tokio::time::sleep(Duration::from_millis(50)).await;

        release_b.notify_one();
        let events_b = collect_until_terminal(&mut process_b).await;
        assert_eq!(event_text(&events_b), "new");
        assert!(
            matches!(
                events_b.last(),
                Some(AgentEvent::Done {
                    termination_reason: TerminationReason::Normal,
                    ..
                })
            ),
            "successor run was cancelled: {:?}",
            events_b.last()
        );
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn immediate_cancel_before_prompt_start_does_not_wait_full_grace() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, false), "ses_immediate", None, tx);
        agent.add_script("ses_immediate", PromptScript::Hang);
        let factory = FakeFactory::new(agent.clone());
        let adapter = Arc::new(test_adapter_with_script(
            factory,
            &script,
            Duration::from_secs(2),
        ));
        let mut process = adapter
            .start_run(test_request(&cwd))
            .await
            .expect("start immediate cancel run");
        let started = tokio::time::Instant::now();
        process.kill().await;
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "immediate cancel waited for grace: {:?}",
            started.elapsed()
        );
        let events = collect_until_terminal(&mut process).await;
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Done {
                termination_reason: TerminationReason::Interrupted,
                ..
            })
        ));
        assert_eq!(calls(&agent).prompts.len(), 0);
        let runtime_alive = {
            let guard = adapter.inner.runtime.lock().await;
            guard.as_ref().is_some_and(|slot| slot.runtime.is_alive())
        };
        assert!(
            runtime_alive,
            "immediate cancel must not kill shared process"
        );
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn resume_failure_falls_back_to_load() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "unused", None, tx);
        agent.set_resume_fails(true);
        agent.add_script(
            "ses_fallback",
            PromptScript::EndTurn {
                updates: vec![text_chunk_update("fallback")],
            },
        );
        let factory = FakeFactory::new(agent.clone());
        let adapter = test_adapter_with_script(factory, &script, Duration::from_millis(50));
        let mut request = test_request(&cwd);
        request.session_id = Some("ses_fallback".into());
        let mut process = adapter.start_run(request).await.expect("fallback run");
        let events = collect_until_terminal(&mut process).await;
        assert_eq!(event_text(&events), "fallback");
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::Done {
                session_id: Some(id),
                termination_reason: TerminationReason::Normal,
                ..
            } if id == "ses_fallback"
        )));
        {
            let recorded = calls(&agent);
            assert_eq!(
                recorded.resumed,
                vec![("ses_fallback".into(), cwd.to_string_lossy().into_owned())]
            );
            assert_eq!(
                recorded.loaded,
                vec![("ses_fallback".into(), cwd.to_string_lossy().into_owned())]
            );
            assert_eq!(recorded.prompts.len(), 1);
        }
        adapter.close().await.expect("close");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unknown_or_cleaned_up_session_permission_is_cancelled_fail_closed() {
        let adapter = OpenCodeAdapter::new();
        let router = AdapterInteractionRouter {
            inner: Arc::downgrade(&adapter.inner),
        };
        let permission_request = |session_id: &str| -> RequestPermissionRequest {
            serde_json::from_value(json!({
                "sessionId": session_id,
                "toolCall": {
                    "toolCallId": "call_1",
                    "title": "Read file",
                    "kind": "read",
                    "status": "pending"
                },
                "options": [
                    { "optionId": "opt_allow", "name": "Allow once", "kind": "allow_once" },
                    { "optionId": "opt_deny", "name": "Reject once", "kind": "reject_once" }
                ]
            }))
            .expect("permission request fixture")
        };

        // An unknown session (for example a child session or a finished run
        // whose routing record was already removed) must fail closed, never
        // fall back to headless read-only auto-allow.
        let outcome = router
            .request_permission(permission_request("ses_unknown"))
            .await;
        assert!(
            matches!(outcome, RequestPermissionOutcome::Cancelled),
            "unknown session must be cancelled, got {outcome:?}"
        );

        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        adapter.inner.register_interaction(
            "ses_cleaned",
            ActiveInteraction {
                runtime_id: 1,
                run_id: 1,
                access: AccessMode::Full,
                cwd: PathBuf::from("/work"),
                interaction: None,
                event_tx,
            },
        );
        adapter
            .inner
            .cancel_interactions_for_session("ses_cleaned", 1)
            .await;
        let outcome = router
            .request_permission(permission_request("ses_cleaned"))
            .await;
        assert!(
            matches!(outcome, RequestPermissionOutcome::Cancelled),
            "cleaned-up session must be cancelled, got {outcome:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn stale_runtime_exit_cancels_its_pending_interactions_after_slot_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "ses_new", None, tx);
        agent.add_script("ses_new", permission_gate_script());
        let factory = FakeFactory::new(agent);
        let adapter = test_adapter_with_script(factory.clone(), &script, Duration::from_millis(50));
        let seen = Arc::new(StdMutex::new(false));
        let release = Arc::new(tokio::sync::Notify::new());
        let cancelled = Arc::new(AtomicUsize::new(0));
        let handler = Arc::new(CancelAwareHandler {
            seen: Arc::clone(&seen),
            release: Arc::clone(&release),
            cancelled: Arc::clone(&cancelled),
        });
        let ctx = crate::acp_interaction::AcpRunContext {
            scope: "oc_chat".into(),
            chat_id: "oc_chat".into(),
            source_message_id: None,
            run_id: 12,
            operator: "ou_user".into(),
            agent_name: "OpenCode".into(),
            cwd: cwd.clone(),
            reply_in_thread: false,
            access: AccessMode::Workspace,
        };
        let mut request = test_request(&cwd);
        request.permissions = RunPermissions {
            default_access: AccessMode::Workspace,
            max_access: AccessMode::Workspace,
            claude_permission_mode: None,
        };
        request.acp_interaction = Some(AcpRunInteraction {
            ctx,
            handler: handler.clone(),
        });
        let mut process = adapter.start_run(request).await.expect("start run");
        loop {
            let batch = next_events_with_timeout(&mut process, Duration::from_secs(2)).await;
            if batch
                .iter()
                .any(|event| matches!(event, AgentEvent::InteractionPending { .. }))
            {
                break;
            }
        }
        assert!(*seen.lock().unwrap());
        let old_runtime_id = {
            let mut guard = adapter.inner.runtime.lock().await;
            let slot = guard.as_mut().expect("runtime slot");
            let old = slot.id;
            // Simulate a replacement runtime already occupying the slot with
            // a newer id before the old exit watcher runs.
            slot.id = old + 100;
            old
        };
        on_runtime_exit(
            Arc::downgrade(&adapter.inner),
            old_runtime_id,
            AcpExitInfo::new("simulated runtime crash", ""),
        )
        .await;
        assert_eq!(cancelled.load(Ordering::SeqCst), 1);
        assert!(adapter.inner.interaction_dispatch("ses_new").is_none());
        assert_eq!(
            adapter
                .inner
                .runtime
                .lock()
                .await
                .as_ref()
                .map(|slot| slot.id),
            Some(old_runtime_id + 100)
        );
        // A duplicate/late exit notification is idempotent.
        on_runtime_exit(
            Arc::downgrade(&adapter.inner),
            old_runtime_id,
            AcpExitInfo::new("simulated runtime crash", ""),
        )
        .await;
        assert_eq!(cancelled.load(Ordering::SeqCst), 1);
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn start_run_falls_back_on_unknown_model_and_effort_with_notices() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(
            init_response(true, true, true),
            "ses_new",
            Some(sample_config_options()),
            tx,
        );
        agent.add_script(
            "ses_new",
            PromptScript::EndTurn {
                updates: vec![text_chunk_update("ok")],
            },
        );
        let factory = FakeFactory::new(agent.clone());
        let adapter = test_adapter_with_script(factory, &script, Duration::from_millis(50));
        let mut request = test_request(&cwd);
        request.model = Some("unknown/model".into());
        request.effort = Some("extreme".into());
        let mut process = adapter.start_run(request).await.expect("start run");
        let events = collect_until_terminal(&mut process).await;

        let notices: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Notice { message } => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            notices
                .iter()
                .any(|message| message.contains("unknown/model") && message.contains("回落默认")),
            "{notices:?}"
        );
        assert!(
            notices
                .iter()
                .any(|message| message.contains("extreme") && message.contains("回落默认")),
            "{notices:?}"
        );
        assert!(matches!(events.first(), Some(AgentEvent::System { .. })));
        assert_eq!(event_text(&events), "ok");
        assert_eq!(calls(&agent).set_configs.len(), 0);
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn config_option_update_refreshes_cached_capabilities_without_starting_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(
            init_response(false, true, true),
            "ses_new",
            Some(sample_config_options()),
            tx,
        );
        agent.add_script(
            "ses_new",
            PromptScript::EndTurn {
                updates: vec![json!({
                    "sessionUpdate": "config_option_update",
                    "configOptions": [
                        {
                            "id": "model",
                            "name": "Model",
                            "category": "model",
                            "type": "select",
                            "currentValue": "p/m3",
                            "options": [
                                { "value": "p/m3", "name": "Model 3" },
                                { "value": "p/m4", "name": "Model 4" }
                            ]
                        },
                        {
                            "id": "thought_level",
                            "name": "Thought",
                            "category": "thought_level",
                            "type": "select",
                            "currentValue": "medium",
                            "options": [{ "value": "medium", "name": "Medium" }]
                        }
                    ]
                })],
            },
        );
        let factory = FakeFactory::new(agent);
        let adapter = test_adapter_with_script(factory.clone(), &script, Duration::from_millis(50));

        let before = adapter.capabilities(Some(&cwd)).await;
        assert_eq!(before.models.len(), 1);
        assert_eq!(before.models[0].id, None);
        assert_eq!(factory.starts.load(Ordering::SeqCst), 0);

        let mut process = adapter
            .start_run(test_request(&cwd))
            .await
            .expect("start run");
        collect_until_terminal(&mut process).await;
        assert_eq!(factory.starts.load(Ordering::SeqCst), 1);

        let after = adapter.capabilities(Some(&cwd)).await;
        assert_eq!(factory.starts.load(Ordering::SeqCst), 1);
        assert_eq!(
            after
                .models
                .iter()
                .filter_map(|option| option.id.as_deref())
                .collect::<Vec<_>>(),
            vec!["p/m3", "p/m4"]
        );
        assert_eq!(
            after
                .efforts
                .iter()
                .filter_map(|option| option.id.as_deref())
                .collect::<Vec<_>>(),
            vec!["medium"]
        );
        adapter.close().await.expect("close");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn runtime_snapshot_and_active_session_config_never_autostart_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(
            init_response(false, true, true),
            "ses_new",
            Some(sample_config_options()),
            tx,
        );
        agent.add_script(
            "ses_new",
            PromptScript::EndTurn {
                updates: vec![text_chunk_update("ok")],
            },
        );
        let factory = FakeFactory::new(agent.clone());
        let adapter = test_adapter_with_script(factory.clone(), &script, Duration::from_millis(50));

        let before = adapter.runtime_snapshot(Some(&cwd), Some("ses_new"));
        assert_eq!(before.runtime_started, Some(false));
        assert!(before.config_options.is_empty());
        adapter
            .apply_session_config("ses_new", &cwd, Some("p/m2"), Some("high"))
            .await
            .expect("no-op apply without runtime");
        assert_eq!(factory.starts.load(Ordering::SeqCst), 0);
        assert_eq!(calls(&agent).set_configs.len(), 0);

        let availability = adapter.availability().await;
        assert!(availability.available, "{availability:?}");
        let mut process = adapter
            .start_run(test_request(&cwd))
            .await
            .expect("start run");
        collect_until_terminal(&mut process).await;
        assert_eq!(factory.starts.load(Ordering::SeqCst), 1);

        let running = adapter.runtime_snapshot(Some(&cwd), Some("ses_new"));
        assert_eq!(running.runtime_started, Some(true));
        assert_eq!(running.version.as_deref(), Some("opencode test"));
        assert_eq!(running.current_model.as_deref(), Some("p/m1"));
        assert_eq!(running.current_effort.as_deref(), Some("low"));
        assert!(
            running.config_options.iter().any(|option| {
                option.id == "model" && option.current.as_deref() == Some("p/m1")
            })
        );

        adapter
            .apply_session_config("ses_new", &cwd, Some("p/m2"), Some("high"))
            .await
            .expect("apply active session config");
        {
            let recorded = calls(&agent);
            assert_eq!(recorded.set_configs.len(), 2);
            assert_eq!(recorded.set_configs[0].0, "ses_new");
            assert_eq!(recorded.set_configs[0].1, "model");
            assert!(recorded.set_configs[0].2.to_string().contains("p/m2"));
            assert_eq!(recorded.set_configs[1].1, "effort");
            assert!(recorded.set_configs[1].2.to_string().contains("high"));
        }
        adapter.close().await.expect("close");
        assert_eq!(
            adapter.runtime_snapshot(Some(&cwd), None).runtime_started,
            Some(false)
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn list_sessions_paginates_filters_cwds_and_uses_cached_titles() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        let other = dir.path().join("other");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(
            init_response_with_list(false, true, true),
            "ses_new",
            Some(sample_config_options()),
            tx,
        );
        agent.add_script(
            "ses_new",
            PromptScript::EndTurn {
                updates: vec![json!({
                    "sessionUpdate": "session_info_update",
                    "title": "Cached title"
                })],
            },
        );
        let cwd_text = cwd.to_string_lossy().into_owned();
        let other_text = other.to_string_lossy().into_owned();
        agent.add_list_response(json!({
            "sessions": [
                {
                    "sessionId": "ses_parent",
                    "cwd": cwd_text,
                    "title": "Newest",
                    "updatedAt": "2026-12-20T12:00:00Z"
                },
                {
                    "sessionId": "ses_child",
                    "cwd": cwd_text,
                    "title": "Child",
                    "_meta": { "opencode/child-session": { "id": "child" } }
                },
                {
                    "sessionId": "ses_other",
                    "cwd": other_text,
                    "title": "Other"
                },
                {
                    "sessionId": "ses_new",
                    "cwd": cwd_text,
                    "updatedAt": "1700000000000"
                }
            ],
            "nextCursor": "cursor-2"
        }));
        agent.add_list_response(json!({
            "sessions": [{
                "sessionId": "ses_old",
                "cwd": cwd_text,
                "title": "Older",
                "updatedAt": "2024-01-01T00:00:00Z"
            }]
        }));
        let factory = FakeFactory::new(agent.clone());
        let adapter = test_adapter_with_script(factory.clone(), &script, Duration::from_millis(50));

        let mut process = adapter
            .start_run(test_request(&cwd))
            .await
            .expect("start run");
        collect_until_terminal(&mut process).await;

        let sessions = adapter.list_sessions(&cwd).await.expect("list sessions");
        assert_eq!(factory.starts.load(Ordering::SeqCst), 1);
        assert_eq!(
            sessions
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            vec!["ses_parent", "ses_old", "ses_new"]
        );
        assert_eq!(sessions[0].title.as_deref(), Some("Newest"));
        assert!(sessions[0].updated_at.is_some());
        assert_eq!(sessions[1].title.as_deref(), Some("Older"));
        assert_eq!(sessions[2].title.as_deref(), Some("Cached title"));
        let requests = calls(&agent).list_requests.clone();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].get("cursor").is_none_or(Value::is_null));
        assert_eq!(requests[1]["cursor"], "cursor-2");
        adapter.close().await.expect("close");
    }

    #[test]
    fn combined_probe_output_is_redacted_and_bounded() {
        let long = format!(
            "api_key=sk-live-123 Authorization: Bearer tok.secret {}",
            "x".repeat(4096)
        );
        let output = combined_output(long.as_bytes(), b"password=hunter2");
        assert!(!output.contains("sk-live-123"));
        assert!(!output.contains("tok.secret"));
        assert!(!output.contains("hunter2"));
        assert!(output.chars().count() <= 2049, "{}", output.chars().count());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn list_sessions_without_capability_returns_actionable_error() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_probe_script(dir.path(), "opencode", true);
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = FakeAgent::new(init_response(false, true, true), "ses_new", None, tx);
        let factory = FakeFactory::new(agent);
        let adapter = test_adapter_with_script(factory, &script, Duration::from_millis(50));
        let error = adapter
            .list_sessions(&cwd)
            .await
            .expect_err("unsupported list capability must error");
        assert!(error.to_string().contains("不支持历史会话列表"), "{error}");
        adapter.close().await.expect("close");
    }
}
