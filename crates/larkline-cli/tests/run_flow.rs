//! End-to-end run-flow tests with a fake outbound transport and a fake agent.
//!
//! Migrated from the former bridge integration suite onto the CLI composition
//! root's core runtime and real lark card renderer.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use lark_channel::media::{DownloadedResource, ResourceDescriptor, ResourceType};
use lark_channel::message::NormalizedMessage;
use larkline_agent::agent_registry::{AgentAdapter, AgentRegistry};
use larkline_agent::agent_runner::{AgentProcess, AgentSpec};
use larkline_agent::{
    AgentAvailability, AgentCapabilities, AgentRunRequest, static_capabilities, static_efforts,
};
use larkline_core::ScopeSettings;
use larkline_core::application::interactions::{AcpRunContext, PermissionRequest};
use larkline_core::application::new_session::{
    NewSessionContext, NewSessionRequest, parse_new_session_args,
};
use larkline_core::application::owner::OwnerGate;
use larkline_core::application::run::{CoreRuntime, CoreRuntimeDeps, RunLimiter};
use larkline_core::config::{AgentKind, MessageReplyMode, Preferences, ProfileConfig};
use larkline_core::domain::action::{
    CardActionContext, CardActionEvent, CardActionOperator, CardActionPayload,
};
use larkline_core::domain::card::RenderedCard;
use larkline_core::domain::cot::{CotCompleteReason, CotEvent, CotRef};
use larkline_core::domain::ids::MessageId;
use larkline_core::domain::project::ProjectEntry;
use larkline_core::ports::callback::{CallbackAuthPort, CallbackTokenPort};
use larkline_core::ports::chat::{ChatInfo, ChatProvisionError, ChatProvisioner};
use larkline_core::ports::cot::{CotPortError, CotTransportPort};
use larkline_core::ports::owner::{OwnerDirectory, OwnerInfo};
use larkline_core::ports::platform::{
    PlatformError, PlatformPort, PlatformStream, ReactionPort, StreamTarget,
};
use larkline_core::ports::repositories::{
    ProjectRepository, RepositoryError, ScopeSettingsRepository, SessionRepository,
    WorkspaceRepository,
};
use larkline_kernel::domain::acp::{
    PermissionOption, PermissionOutcome, ToolCallFields, ToolCallLocation, ToolCallUpdate,
};
use larkline_lark::LarkCardRenderer;
use larkline_lark::callback::CallbackTokens;
use larkline_lark::media::{MediaCache, ResourceDownloader};
use larkline_persistence::{
    AppPaths, FilePendingRepository, FileProfileRepository, FileProjectRepository,
    FileScopeSettingsRepository, FileSessionRepository, FileWorkspaceRepository, ProjectStore,
    ScopeSettingsStore, SessionStore, WorkspaceStore, migrate_legacy_state,
};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// Fake transport
// ---------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Debug, Clone)]
enum Frame {
    Text {
        chat_id: String,
        text: String,
    },
    Dm {
        open_id: String,
        text: String,
    },
    Markdown {
        chat_id: String,
        markdown: String,
    },
    Card {
        chat_id: String,
        message_id: String,
        card: Value,
    },
    ReplyText {
        parent: String,
        text: String,
    },
    ReplyMarkdown {
        parent: String,
        markdown: String,
    },
    ReplyCard {
        parent: String,
        message_id: String,
        card: Value,
    },
    UpdateCard {
        message_id: String,
        card: Value,
    },
    CardEntity {
        card_id: String,
        card: Value,
    },
    CardReference {
        chat_id: String,
        card_id: String,
        message_id: String,
    },
    CardReferenceReply {
        parent: String,
        card_id: String,
        message_id: String,
    },
    StreamStart {
        message_id: String,
        card: Value,
    },
    StreamCard {
        message_id: String,
        card: Value,
    },
    StreamContent {
        message_id: String,
        content: String,
    },
    StreamFinish {
        message_id: String,
        content: String,
    },
}

#[derive(Default)]
struct FakeState {
    frames: Vec<Frame>,
    next_id: u64,
}

#[derive(Clone, Default)]
struct FakeTransport {
    state: Arc<Mutex<FakeState>>,
}

impl FakeTransport {
    fn frames(&self) -> Vec<Frame> {
        self.state
            .lock()
            .expect("fake transport state")
            .frames
            .clone()
    }

    fn next(&self, prefix: &str) -> String {
        let mut state = self.state.lock().expect("fake transport state");
        state.next_id += 1;
        format!("{prefix}_{}", state.next_id)
    }

    fn push(&self, frame: Frame) {
        self.state
            .lock()
            .expect("fake transport state")
            .frames
            .push(frame);
    }
}

#[async_trait]
impl PlatformPort for FakeTransport {
    async fn send_text(&self, chat_id: &str, text: String) -> Result<MessageId, PlatformError> {
        let id = self.next("om_text");
        self.push(Frame::Text {
            chat_id: chat_id.to_string(),
            text,
        });
        Ok(MessageId(id))
    }

    async fn send_dm_text(&self, open_id: &str, text: String) -> Result<MessageId, PlatformError> {
        let id = self.next("om_dm");
        self.push(Frame::Dm {
            open_id: open_id.to_string(),
            text,
        });
        Ok(MessageId(id))
    }

    async fn send_markdown(
        &self,
        chat_id: &str,
        markdown: String,
    ) -> Result<MessageId, PlatformError> {
        let id = self.next("om_md");
        self.push(Frame::Markdown {
            chat_id: chat_id.to_string(),
            markdown,
        });
        Ok(MessageId(id))
    }

    async fn send_card(
        &self,
        chat_id: &str,
        card: &RenderedCard,
    ) -> Result<MessageId, PlatformError> {
        let id = self.next("om_card");
        self.push(Frame::Card {
            chat_id: chat_id.to_string(),
            message_id: id.clone(),
            card: card.as_value().clone(),
        });
        Ok(MessageId(id))
    }

    async fn reply_text(
        &self,
        parent: &MessageId,
        text: String,
    ) -> Result<MessageId, PlatformError> {
        let id = self.next("om_reply_text");
        self.push(Frame::ReplyText {
            parent: parent.0.clone(),
            text,
        });
        Ok(MessageId(id))
    }

    async fn reply_markdown(
        &self,
        parent: &MessageId,
        markdown: String,
    ) -> Result<MessageId, PlatformError> {
        let id = self.next("om_reply_md");
        self.push(Frame::ReplyMarkdown {
            parent: parent.0.clone(),
            markdown,
        });
        Ok(MessageId(id))
    }

    async fn reply_card(
        &self,
        parent: &MessageId,
        card: &RenderedCard,
    ) -> Result<MessageId, PlatformError> {
        let id = self.next("om_reply_card");
        self.push(Frame::ReplyCard {
            parent: parent.0.clone(),
            message_id: id.clone(),
            card: card.as_value().clone(),
        });
        Ok(MessageId(id))
    }

    async fn send_card_reference(
        &self,
        chat_id: &str,
        card_id: &str,
    ) -> Result<MessageId, PlatformError> {
        let id = self.next("om_ref");
        self.push(Frame::CardReference {
            chat_id: chat_id.to_string(),
            card_id: card_id.to_string(),
            message_id: id.clone(),
        });
        Ok(MessageId(id))
    }

    async fn reply_card_reference(
        &self,
        parent: &MessageId,
        card_id: &str,
    ) -> Result<MessageId, PlatformError> {
        let id = self.next("om_ref_reply");
        self.push(Frame::CardReferenceReply {
            parent: parent.0.clone(),
            card_id: card_id.to_string(),
            message_id: id.clone(),
        });
        Ok(MessageId(id))
    }

    async fn update_card_message(
        &self,
        message_id: &str,
        card: &RenderedCard,
    ) -> Result<(), PlatformError> {
        self.push(Frame::UpdateCard {
            message_id: message_id.to_string(),
            card: card.as_value().clone(),
        });
        Ok(())
    }

    async fn create_card_entity(&self, card: &RenderedCard) -> Result<String, PlatformError> {
        let id = self.next("card");
        self.push(Frame::CardEntity {
            card_id: id.clone(),
            card: card.as_value().clone(),
        });
        Ok(id)
    }

    async fn start_stream(
        &self,
        _target: StreamTarget<'_>,
        card: RenderedCard,
        _element_id: &str,
    ) -> Result<Box<dyn PlatformStream>, PlatformError> {
        let id = self.next("om_stream");
        self.push(Frame::StreamStart {
            message_id: id.clone(),
            card: card.as_value().clone(),
        });
        Ok(Box::new(FakeStream {
            message_id: id,
            transport: self.clone(),
            live: true,
        }))
    }
}

struct FakeStream {
    message_id: String,
    transport: FakeTransport,
    live: bool,
}

#[async_trait]
impl PlatformStream for FakeStream {
    fn message_id(&self) -> &str {
        &self.message_id
    }

    fn is_live(&self) -> bool {
        self.live
    }

    async fn set_content(&mut self, content: &str) -> Result<bool, PlatformError> {
        if !self.live {
            return Ok(false);
        }
        self.transport.push(Frame::StreamContent {
            message_id: self.message_id.clone(),
            content: content.to_string(),
        });
        Ok(true)
    }

    async fn set_card(&mut self, card: &RenderedCard) -> Result<bool, PlatformError> {
        if !self.live {
            return Ok(false);
        }
        self.transport.push(Frame::StreamCard {
            message_id: self.message_id.clone(),
            card: card.as_value().clone(),
        });
        Ok(true)
    }

    async fn finish(&mut self, content: &str) -> Result<bool, PlatformError> {
        self.transport.push(Frame::StreamFinish {
            message_id: self.message_id.clone(),
            content: content.to_string(),
        });
        self.live = false;
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// Fakes for reactions, COT, owner, attachments and agents
// ---------------------------------------------------------------------------

struct NoopReaction;

#[async_trait]
impl ReactionPort for NoopReaction {
    async fn add(&self, _message_id: &str, _emoji_type: &str) -> Result<String, PlatformError> {
        Ok("re_fake".to_string())
    }

    async fn remove(&self, _message_id: &str, _reaction_id: &str) -> Result<(), PlatformError> {
        Ok(())
    }
}

struct NoopCot;

#[async_trait]
impl CotTransportPort for NoopCot {
    async fn create(
        &self,
        _chat_id: &str,
        _origin_message_id: Option<&str>,
    ) -> Result<CotRef, CotPortError> {
        Ok(CotRef::new("cot_fake", "om_cot_fake"))
    }

    async fn update(&self, _reference: &CotRef, _events: &[CotEvent]) -> Result<(), CotPortError> {
        Ok(())
    }

    async fn complete(
        &self,
        _reference: &CotRef,
        _reason: CotCompleteReason,
    ) -> Result<(), CotPortError> {
        Ok(())
    }
}

struct FailingOwner;

#[async_trait]
impl OwnerDirectory for FailingOwner {
    async fn fetch_owner(&self, _app_id: &str) -> Result<Option<OwnerInfo>, String> {
        Err("offline test".to_string())
    }
}

struct FailingDownloader {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl ResourceDownloader for FailingDownloader {
    async fn download(
        &self,
        _resource: &ResourceDescriptor,
    ) -> Result<DownloadedResource, larkline_lark::media::MediaError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(larkline_lark::media::MediaError::Download(
            "attachment download failed in test".into(),
        ))
    }
}

struct RecordingAdapter {
    kind: AgentKind,
    binary: PathBuf,
    requests: Arc<Mutex<Vec<AgentRunRequest>>>,
    closes: Arc<AtomicUsize>,
}

#[async_trait]
impl AgentAdapter for RecordingAdapter {
    fn kind(&self) -> AgentKind {
        self.kind
    }

    async fn availability(&self) -> AgentAvailability {
        AgentAvailability::available(self.binary.clone())
    }

    async fn capabilities(&self, _project: Option<&Path>) -> AgentCapabilities {
        static_capabilities(self.kind)
    }

    async fn start_run(&self, request: AgentRunRequest) -> anyhow::Result<AgentProcess> {
        self.requests.lock().unwrap().push(request.clone());
        let spec = AgentSpec {
            kind: AgentKind::Claude,
            approvals: request.approvals,
            binary: self.binary.clone(),
            cwd: request.cwd,
            prompt: request.prompt,
            session_id: request.session_id,
            model: request.model,
            effort: request.effort,
            permissions: request.permissions,
            images: request.images,
            bot_open_id: request.bot_open_id,
            bot_name: request.bot_name,
            extra_args: Vec::new(),
            codex_mode: None,
        };
        AgentProcess::spawn(spec).await
    }

    async fn close(&self) -> anyhow::Result<()> {
        self.closes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Test runtime harness (Bridge-shaped shim over CoreRuntime)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct TestScopeSettingsStore(Arc<FileScopeSettingsRepository>);

impl TestScopeSettingsStore {
    async fn get(&self, scope: &str) -> Option<ScopeSettings> {
        self.0.get(scope).await.ok().flatten()
    }

    async fn set(&self, scope: &str, settings: ScopeSettings) -> Result<(), RepositoryError> {
        self.0.set(scope, settings).await
    }

    async fn entries(&self) -> BTreeMap<String, ScopeSettings> {
        self.0.entries().await.unwrap_or_default()
    }
}

#[derive(Clone)]
struct TestProjectStore(Arc<FileProjectRepository>);

impl TestProjectStore {
    async fn get(&self, name: &str) -> Option<ProjectEntry> {
        self.0.get(name).await.ok().flatten()
    }

    async fn entries(&self) -> Vec<ProjectEntry> {
        self.0.list().await.unwrap_or_default()
    }
}

struct TestBridge {
    core: Arc<CoreRuntime>,
    agent_registry: Arc<AgentRegistry>,
    scope_settings: Arc<FileScopeSettingsRepository>,
    projects: Arc<FileProjectRepository>,
}

type Bridge = TestBridge;

impl std::ops::Deref for TestBridge {
    type Target = Arc<CoreRuntime>;

    fn deref(&self) -> &Arc<CoreRuntime> {
        &self.core
    }
}

impl TestBridge {
    async fn handle_message(&self, message: NormalizedMessage) {
        let inbound = larkline_cli::runtime::channel::inbound_message(&message);
        self.core.handle_message(inbound).await;
    }

    fn agent_registry(&self) -> &Arc<AgentRegistry> {
        &self.agent_registry
    }

    fn scope_settings_store(&self) -> TestScopeSettingsStore {
        TestScopeSettingsStore(self.scope_settings.clone())
    }

    fn projects_store(&self) -> TestProjectStore {
        TestProjectStore(self.projects.clone())
    }
}

fn card_profile() -> ProfileConfig {
    let mut profile = ProfileConfig::default();
    let preferences = profile.preferences.get_or_insert_with(Preferences::default);
    preferences.message_reply = Some(MessageReplyMode::Card);
    profile
}

fn markdown_profile() -> ProfileConfig {
    let mut profile = ProfileConfig::default();
    let preferences = profile.preferences.get_or_insert_with(Preferences::default);
    preferences.message_reply = Some(MessageReplyMode::Markdown);
    preferences.show_tool_calls = Some(false);
    profile
}

fn test_bridge(
    root: &Path,
    profile: ProfileConfig,
    agent: PathBuf,
    downloader: Arc<dyn ResourceDownloader>,
    idle_unit: Option<Duration>,
) -> (Arc<Bridge>, FakeTransport) {
    test_bridge_with_safe_age(root, profile, agent, downloader, idle_unit, None, None)
}

fn test_bridge_with_safe_age(
    root: &Path,
    profile: ProfileConfig,
    agent: PathBuf,
    downloader: Arc<dyn ResourceDownloader>,
    idle_unit: Option<Duration>,
    card_safe_age: Option<Duration>,
    approval_timeout: Option<Duration>,
) -> (Arc<Bridge>, FakeTransport) {
    build_test_bridge(
        root,
        profile,
        agent,
        downloader,
        Arc::new(NoopReaction),
        Arc::new(SessionFakeProvisioner::default()),
        idle_unit,
        card_safe_age,
        approval_timeout,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_test_bridge(
    root: &Path,
    profile: ProfileConfig,
    agent: PathBuf,
    downloader: Arc<dyn ResourceDownloader>,
    reaction_transport: Arc<dyn ReactionPort>,
    chat_provisioner: Arc<dyn ChatProvisioner>,
    idle_unit: Option<Duration>,
    card_safe_age: Option<Duration>,
    approval_timeout: Option<Duration>,
) -> (Arc<Bridge>, FakeTransport) {
    let paths = AppPaths::resolve(root, "test").expect("app paths");
    std::fs::create_dir_all(&paths.profile_dir).expect("profile dir");
    let default_workspace_dir = root.join("workspace");
    let media = Arc::new(MediaCache::new(paths.media_dir.clone(), downloader));
    let fake = FakeTransport::default();
    let transport: Arc<dyn PlatformPort> = Arc::new(fake.clone());

    let workspaces_store =
        WorkspaceStore::load_with_default(&paths.workspaces_file, &default_workspace_dir)
            .expect("workspaces store");
    let mut projects_store = ProjectStore::load(&paths.projects_file).expect("projects store");
    let mut scope_settings_store =
        ScopeSettingsStore::load(&paths.scope_settings_file).expect("scope settings store");
    let mut sessions_store = SessionStore::load(&paths.sessions_file).expect("sessions store");
    let migration = migrate_legacy_state(
        &profile,
        &workspaces_store,
        &mut projects_store,
        &mut scope_settings_store,
        &mut sessions_store,
    );
    if migration.changed() {
        projects_store.save().expect("save projects");
        scope_settings_store.save().expect("save scope settings");
        sessions_store.save().expect("save sessions");
    }

    let sessions: Arc<dyn SessionRepository> =
        Arc::new(FileSessionRepository::from_store(sessions_store));
    let workspaces: Arc<dyn WorkspaceRepository> =
        Arc::new(FileWorkspaceRepository::from_store(workspaces_store));
    let projects = Arc::new(FileProjectRepository::from_store(projects_store));
    let scope_settings = Arc::new(FileScopeSettingsRepository::from_store(
        scope_settings_store,
    ));
    let profile_repo = Arc::new(FileProfileRepository::new(
        paths.config_file.clone(),
        "test",
        default_workspace_dir.clone(),
        paths.secrets_file.clone(),
        paths.keystore_salt_file.clone(),
    ));

    let registry = AgentRegistry::new();
    registry.set_enabled_agents(profile.enabled_agents());
    if let Some(agents) = profile.agents.as_ref()
        && let Some(binaries) = agents.binaries.as_ref()
    {
        registry.set_binary_overrides(
            binaries
                .iter()
                .map(|(kind, path)| (*kind, PathBuf::from(path))),
        );
    }
    let default_agent = profile.default_agent();
    if registry.binary_override(default_agent).is_none() && !agent.as_os_str().is_empty() {
        registry.set_binary_override(default_agent, agent.clone());
    }
    let agent_registry = Arc::new(registry);
    let tokens: Arc<dyn CallbackTokenPort> = Arc::new(CallbackTokens::new());
    let callback_auth: Option<Arc<dyn CallbackAuthPort>> = None;

    let mut core = CoreRuntime::new(CoreRuntimeDeps {
        transport,
        cards: Arc::new(LarkCardRenderer),
        reaction_transport,
        cot_transport: Arc::new(NoopCot),
        profile: profile.clone(),
        profile_repo,
        profile_name: "test".to_string(),
        default_workspace_dir,
        agent_binary: agent,
        bot_open_id: None,
        bot_name: None,
        tokens,
        callback_auth,
        run_limit: Arc::new(RunLimiter::new(profile.max_concurrent_runs())),
        owner: OwnerGate::new(Arc::new(FailingOwner)),
        sessions,
        workspaces,
        projects: projects.clone(),
        scope_settings: scope_settings.clone(),
        agent_registry: agent_registry.clone(),
        chat_provisioner,
        media,
        pending_store: Arc::new(FilePendingRepository::new(paths.pending_file.clone())),
        acp_interaction_timeout: None,
        durable: None,
    });
    if let Some(unit) = idle_unit {
        core = core.with_idle_timeout_unit(unit);
    }
    if let Some(safe_age) = card_safe_age {
        core = core.with_card_safe_age(safe_age);
    }
    if let Some(timeout) = approval_timeout {
        core = core.with_approval_timeout(timeout);
    }
    (
        Arc::new(TestBridge {
            core: Arc::new(core),
            agent_registry,
            scope_settings,
            projects,
        }),
        fake,
    )
}

fn fake_agent(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("fake-claude");
    std::fs::write(&path, body).expect("fake agent script");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("fake agent executable");
    path
}

fn message(id: &str, chat_id: &str, text: &str) -> NormalizedMessage {
    serde_json::from_value(json!({
        "message_id": id,
        "chat_id": chat_id,
        "chat_type": "p2p",
        "sender_id": "ou_user",
        "sender": { "open_id": "ou_user", "sender_type": "user" },
        "text": text,
    }))
    .expect("normalized message fixture")
}

fn image_resource(message_id: &str) -> ResourceDescriptor {
    ResourceDescriptor {
        message_id: message_id.to_string(),
        resource_type: ResourceType::Image,
        file_key: None,
        image_key: Some("img_fake".to_string()),
        file_name: None,
        duration_ms: None,
    }
}

fn assistant_text(message_id: &str, text: &str) -> String {
    json!({
        "type": "assistant",
        "message": {
            "id": message_id,
            "content": [{ "type": "text", "text": text }],
        }
    })
    .to_string()
}

fn claude_init(session: &str) -> String {
    json!({
        "type": "system",
        "subtype": "init",
        "session_id": session,
        "cwd": "/work",
        "model": "fake",
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// Waiting and frame helpers
// ---------------------------------------------------------------------------

/// Poll `predicate` until it holds, panicking with the observed frames after
/// `timeout`. Polling is cheaper and more debuggable than a sleep for a fixed
/// duration, and keeps the tests deterministic on slow CI.
async fn wait_for(
    transport: &FakeTransport,
    timeout: Duration,
    mut predicate: impl FnMut(&[Frame]) -> bool,
) {
    // Many run-flow tests spawn shell scripts in parallel; on loaded CI or
    // local machines a child process can take a few seconds to produce its
    // first line. Keep per-call waits short in the assertion message but do
    // not turn CPU contention into a false failure.
    let deadline = tokio::time::Instant::now() + timeout.max(Duration::from_secs(10));
    loop {
        let frames = transport.frames();
        if predicate(&frames) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for run-flow frame; observed {frames:#?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn stream_cards(frames: &[Frame]) -> Vec<Value> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::StreamStart { card, .. } | Frame::StreamCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .collect()
}

fn stream_card_text(frames: &[Frame]) -> Vec<String> {
    stream_cards(frames)
        .iter()
        .map(|card| serde_json::to_string(card).expect("serialize card"))
        .collect()
}

fn last_stream_card(frames: &[Frame]) -> Value {
    stream_cards(frames)
        .last()
        .cloned()
        .expect("run produced a streaming card")
}

fn card_json(card: &Value) -> String {
    serde_json::to_string(card).expect("serialize card")
}

fn has_button(card: &Value) -> bool {
    let elements = card
        .pointer("/body/elements")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    elements.iter().any(|element| element["tag"] == "button")
        || card_json(card).contains("__bridge_cb")
}

fn element_tags(card: &Value) -> Vec<String> {
    card.pointer("/body/elements")
        .and_then(Value::as_array)
        .map(|elements| {
            elements
                .iter()
                .filter_map(|element| element["tag"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn text_frames(frames: &[Frame]) -> Vec<String> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn happy_path_renders_running_card_tool_events_and_terminal_card() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!(
        "#!/bin/sh\n\
         cat > /dev/null\n\
         printf '%s\\n' '{}'\n\
         printf '%s\\n' '{}'\n\
         printf '%s\\n' '{}'\n\
         printf '%s\\n' '{}'\n\
         printf '%s\\n' '{}'\n",
        claude_init("sess-happy"),
        assistant_text("m1", "working on it"),
        json!({
            "type": "assistant",
            "message": {
                "id": "m2",
                "content": [{
                    "type": "tool_use",
                    "id": "tool-1",
                    "name": "Bash",
                    "input": { "command": "pwd" }
                }]
            }
        }),
        json!({
            "type": "user",
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "tool-1",
                    "content": "/work"
                }]
            }
        }),
        assistant_text("m3", "hello from fake"),
    ) + &format!(
        "printf '%s\\n' '{}'\n",
        json!({
            "type": "result",
            "session_id": "sess-happy",
            "usage": { "input_tokens": 3, "output_tokens": 4 }
        })
    );
    let agent = fake_agent(dir.path(), &body);
    let calls = Arc::new(AtomicUsize::new(0));
    let (bridge, transport) = test_bridge(
        dir.path(),
        card_profile(),
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::clone(&calls),
        }),
        None,
    );

    bridge
        .handle_message(message("om_run", "oc_flow", "hello"))
        .await;

    wait_for(&transport, Duration::from_secs(5), |frames| {
        stream_cards(frames)
            .last()
            .is_some_and(|card| card_json(card).contains("已完成"))
    })
    .await;

    let frames = transport.frames();
    let cards = stream_cards(&frames);
    assert!(cards.len() >= 2, "running + terminal frames: {frames:#?}");

    let running = &cards[0];
    assert!(
        card_json(running).contains("启动中"),
        "first frame is the running card: {running}"
    );
    assert!(
        has_button(running),
        "a live rich card carries the stop button: {running}"
    );

    let terminal = last_stream_card(&frames);
    assert!(
        card_json(&terminal).contains("hello from fake"),
        "the terminal card carries the final answer: {terminal}"
    );
    assert!(
        card_json(&terminal).contains("已完成"),
        "the terminal card reports the completion status: {terminal}"
    );
    assert!(
        card_json(&terminal).contains("Bash"),
        "the tool call is folded into the rich card: {terminal}"
    );
    assert!(
        !has_button(&terminal),
        "a finished card must not keep a live stop button: {terminal}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no attachment to download");
    assert!(
        transport.frames().iter().all(|frame| !matches!(
            frame,
            Frame::Text { text, .. } if text.contains("hello from fake")
        )),
        "the final answer stays in the card, not a separate text message"
    );
}

#[tokio::test]
async fn stop_finalizes_the_partial_answer_without_a_live_button() {
    let dir = tempfile::tempdir().unwrap();
    // The second event lands just after the 900 ms card-update throttle, so
    // the test can observe a frame containing the partial answer before it
    // sends `/stop`. The agent then stays silent until the run is interrupted.
    let body = format!(
        "#!/bin/sh\n\
         cat > /dev/null\n\
         printf '%s\\n' '{}'\n\
         printf '%s\\n' '{}'\n\
         sleep 1\n\
         printf '%s\\n' '{}'\n\
         sleep 30\n",
        claude_init("sess-stop"),
        assistant_text("m1", "partial answer"),
        assistant_text("m2", "still working"),
    );
    let agent = fake_agent(dir.path(), &body);
    let (bridge, transport) = test_bridge(
        dir.path(),
        card_profile(),
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        None,
    );

    bridge
        .handle_message(message("om_run", "oc_flow", "do some work"))
        .await;

    // Wait until the run loop has folded the partial text into a card frame.
    // That proves the partial answer lives in the view before the interrupt.
    wait_for(&transport, Duration::from_secs(3), |frames| {
        stream_cards(frames)
            .iter()
            .any(|card| card_json(card).contains("partial answer"))
    })
    .await;

    // `/stop` arrives as a second message in the same scope.
    bridge
        .handle_message(message("om_stop", "oc_flow", "/stop"))
        .await;

    wait_for(&transport, Duration::from_secs(5), |frames| {
        stream_cards(frames)
            .last()
            .is_some_and(|card| card_json(card).contains("已被中断"))
    })
    .await;

    let frames = transport.frames();
    let terminal = last_stream_card(&frames);
    assert!(
        card_json(&terminal).contains("partial answer"),
        "the interrupted terminal card keeps the partial answer: {terminal}"
    );
    assert!(
        card_json(&terminal).contains("已被中断"),
        "the terminal card renders the stop notice: {terminal}"
    );
    assert!(
        !has_button(&terminal),
        "an interrupted card has no live stop button: {terminal}"
    );
    assert_eq!(
        terminal
            .pointer("/config/summary/content")
            .and_then(Value::as_str),
        Some("已中断"),
        "the terminal summary says the run was interrupted"
    );
    assert!(
        text_frames(&frames)
            .iter()
            .any(|text| text.contains("已停止当前任务")),
        "the `/stop` command itself replies: {:?}",
        text_frames(&frames)
    );
}

#[tokio::test]
async fn idle_timeout_stops_a_silent_agent_with_the_timeout_notice() {
    let dir = tempfile::tempdir().unwrap();
    let agent = fake_agent(dir.path(), "#!/bin/sh\ncat > /dev/null\nsleep 30\n");
    let (bridge, transport) = test_bridge(
        dir.path(),
        card_profile(),
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        // One configured minute is 40 ms in this test, so the `/timeout 1`
        // override below expires deterministically without a real sleep.
        Some(Duration::from_millis(40)),
    );

    // Set the per-scope override through the real command path, then run.
    bridge
        .handle_message(message("om_timeout", "oc_flow", "/timeout 1"))
        .await;
    bridge
        .handle_message(message("om_run", "oc_flow", "stay silent"))
        .await;

    wait_for(&transport, Duration::from_secs(5), |frames| {
        stream_cards(frames)
            .last()
            .is_some_and(|card| card_json(card).contains("无响应"))
    })
    .await;

    let frames = transport.frames();
    let terminal = last_stream_card(&frames);
    let terminal_json = card_json(&terminal);
    assert!(
        terminal_json.contains("1 分钟无响应"),
        "the notice reports the configured scope override: {terminal}"
    );
    assert!(
        terminal_json.contains("已自动终止"),
        "the notice says the run was stopped automatically: {terminal}"
    );
    assert!(
        !has_button(&terminal),
        "a timed-out card has no live stop button: {terminal}"
    );
    assert_eq!(
        terminal
            .pointer("/config/summary/content")
            .and_then(Value::as_str),
        Some("已超时"),
        "the terminal summary says the run timed out"
    );
}

#[tokio::test]
async fn markdown_mode_frames_have_no_tools_footer_or_button() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!(
        "#!/bin/sh\n\
         cat > /dev/null\n\
         printf '%s\\n' '{}'\n\
         printf '%s\\n' '{}'\n\
         printf '%s\\n' '{}'\n",
        claude_init("sess-markdown"),
        assistant_text("m1", "markdown answer"),
        json!({
            "type": "assistant",
            "message": {
                "id": "m2",
                "content": [{
                    "type": "tool_use",
                    "id": "tool-1",
                    "name": "Bash",
                    "input": { "command": "pwd" }
                }]
            }
        }),
    ) + &format!(
        "printf '%s\\n' '{}'\n",
        json!({
            "type": "result",
            "session_id": "sess-markdown",
            "usage": { "input_tokens": 1, "output_tokens": 2 }
        })
    );
    let agent = fake_agent(dir.path(), &body);
    let (bridge, transport) = test_bridge(
        dir.path(),
        markdown_profile(),
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        None,
    );

    bridge
        .handle_message(message("om_md", "oc_flow", "markdown please"))
        .await;

    wait_for(&transport, Duration::from_secs(5), |frames| {
        frames
            .iter()
            .any(|frame| matches!(frame, Frame::StreamFinish { .. }))
    })
    .await;

    let frames = transport.frames();
    for card in stream_cards(&frames) {
        assert_eq!(
            element_tags(&card),
            vec!["markdown".to_string()],
            "a markdown card is one markdown element: {card}"
        );
        assert!(
            !has_button(&card),
            "markdown frames never carry a stop button: {card}"
        );
        assert!(
            !card_json(&card).contains("Bash"),
            "showToolCalls=false keeps tool summaries out of the frame: {card}"
        );
    }

    let finish = frames
        .iter()
        .find_map(|frame| match frame {
            Frame::StreamFinish { content, .. } => Some(content.clone()),
            _ => None,
        })
        .expect("markdown run finishes the streaming card");
    assert!(
        finish.contains("markdown answer"),
        "the final markdown body carries the answer: {finish}"
    );
    assert!(
        !finish.contains("Bash"),
        "the final markdown body has no tool summary: {finish}"
    );
    // No rich-card footer element, metadata note or tool panel survives in
    // markdown mode. The single markdown element may still carry the text
    // renderer's running status phrase; that is body text, not a footer
    // element (matches the TS renderer).
    for text in stream_card_text(&frames)
        .iter()
        .chain(std::iter::once(&finish))
    {
        assert!(
            !text.contains("\"tag\":\"note\"")
                && !text.contains("Claude Code ·")
                && !text.contains("collapsible_panel"),
            "markdown frames carry no footer element or metadata note: {text}"
        );
    }
    assert!(
        !frames.iter().any(|frame| matches!(
            frame,
            Frame::Text { .. } | Frame::Markdown { .. } | Frame::Card { .. }
        )),
        "markdown mode delivers the answer through the streaming card only: {frames:#?}"
    );
}

#[tokio::test]
async fn attachment_download_failure_does_not_fail_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!(
        "#!/bin/sh\n\
         cat > /dev/null\n\
         printf '%s\\n' '{}'\n\
         printf '%s\\n' '{}'\n",
        claude_init("sess-attachment"),
        assistant_text("m1", "answer despite the failed attachment"),
    ) + &format!(
        "printf '%s\\n' '{}'\n",
        json!({
            "type": "result",
            "session_id": "sess-attachment",
            "usage": { "input_tokens": 1, "output_tokens": 2 }
        })
    );
    let agent = fake_agent(dir.path(), &body);
    let calls = Arc::new(AtomicUsize::new(0));
    let (bridge, transport) = test_bridge(
        dir.path(),
        card_profile(),
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::clone(&calls),
        }),
        None,
    );

    let mut inbound = message("om_image", "oc_flow", "look at this");
    inbound.resources = vec![image_resource("om_image")];
    bridge.handle_message(inbound).await;

    wait_for(&transport, Duration::from_secs(5), |frames| {
        stream_cards(frames)
            .last()
            .is_some_and(|card| card_json(card).contains("已完成"))
    })
    .await;

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the bridge attempted the attachment download"
    );
    let terminal = last_stream_card(&transport.frames());
    assert!(
        card_json(&terminal).contains("answer despite the failed attachment"),
        "the failed download does not fail the run: {terminal}"
    );
    assert!(
        !card_json(&terminal).contains("失败"),
        "the failed optional attachment is not reported as a run failure: {terminal}"
    );
    assert!(
        !has_button(&terminal),
        "the run finalized normally: {terminal}"
    );
}

/// A run that outlives the progress card's safe age gets a second card; the
/// old card is finalized with a pointer and the answer lands on the new one.
#[tokio::test]
async fn long_runs_roll_over_to_a_second_card_and_finish_there() {
    let dir = tempfile::tempdir().unwrap();
    let body = format!(
        "#!/bin/sh\n\
         cat > /dev/null\n\
         printf '%s\\n' '{}'\n\
         printf '%s\\n' '{}'\n\
         sleep 0.5\n\
         printf '%s\\n' '{}'\n\
         printf '%s\\n' '{}'\n",
        claude_init("sess-roll"),
        assistant_text("m1", "before rollover"),
        assistant_text("m2", "after rollover"),
        json!({
            "type": "result",
            "session_id": "sess-roll",
            "usage": { "input_tokens": 1, "output_tokens": 2 }
        })
    );
    let agent = fake_agent(dir.path(), &body);
    let calls = Arc::new(AtomicUsize::new(0));
    let (bridge, transport) = test_bridge_with_safe_age(
        dir.path(),
        card_profile(),
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::clone(&calls),
        }),
        None,
        Some(Duration::from_millis(120)),
        None,
    );

    bridge
        .handle_message(message("om_roll", "oc_flow", "go"))
        .await;

    wait_for(&transport, Duration::from_secs(4), |frames| {
        let starts = frames
            .iter()
            .filter(|frame| matches!(frame, Frame::StreamStart { .. }))
            .count();
        starts >= 2
            && frames.iter().any(|frame| {
                matches!(
                    frame,
                    Frame::StreamCard { card, .. } if card_json(card).contains("已完成")
                )
            })
    })
    .await;

    let frames = transport.frames();
    let starts: Vec<String> = frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::StreamStart { message_id, .. } => Some(message_id.clone()),
            _ => None,
        })
        .collect();
    assert!(
        starts.len() >= 2,
        "expected a continuation card, got {starts:?}"
    );
    let head_id = &starts[0];
    let tail_id = starts.last().expect("tail card");

    let head_last = frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::StreamCard { message_id, card } if message_id == head_id => Some(card),
            _ => None,
        })
        .next_back()
        .expect("head card got a final frame");
    let head_json = card_json(head_last);
    assert!(
        head_json.contains("接续到下一张卡片"),
        "head card points at the continuation: {head_json}"
    );
    assert!(
        !has_button(head_last),
        "the rolled-over head card has no live stop button: {head_json}"
    );

    let tail_text = frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::StreamStart { message_id, card } | Frame::StreamCard { message_id, card }
                if message_id == tail_id =>
            {
                Some(card_json(card))
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        tail_text.contains("接续上一张卡片"),
        "continuation card says what it is: {tail_text}"
    );
    assert!(
        tail_text.contains("after rollover"),
        "continuation card streams the tail: {tail_text}"
    );
    assert!(
        tail_text.contains("before rollover") && tail_text.contains("after rollover"),
        "the final card carries the complete answer: {tail_text}"
    );

    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame, Frame::Card { .. } | Frame::ReplyCard { .. })),
        "a rolled-over run finishes on its last card instead of sending a separate one"
    );
}

fn card_click(value: Value, message_id: &str, chat_id: &str, operator: &str) -> CardActionEvent {
    CardActionEvent {
        operator: CardActionOperator {
            tenant_key: None,
            user_id: None,
            open_id: Some(operator.to_string()),
            union_id: None,
        },
        action: CardActionPayload {
            value,
            form_value: None,
            raw: Value::Null,
        },
        card_context: Some(CardActionContext {
            url: None,
            preview_token: None,
            open_message_id: Some(message_id.to_string()),
            open_chat_id: Some(chat_id.to_string()),
            raw: Value::Null,
        }),
        raw: Value::Null,
    }
}

/// A workspace/`default` profile routes Claude's tool prompt to an approval
/// card; allowing it resumes the run and records the control response.
#[tokio::test]
async fn approval_card_allows_a_blocked_tool_and_resumes_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"#!/bin/sh
read prompt
printf '%s\n' '{"type":"system","subtype":"init","session_id":"sess-appr"}'
printf '%s\n' '{"type":"assistant","message":{"id":"m1","content":[{"type":"tool_use","id":"call-1","name":"Bash","input":{"command":"pwd"}}]}}'
printf '%s\n' '{"type":"control_request","request_id":"req-1","request":{"subtype":"can_use_tool","tool_name":"Bash","display_name":"Bash","input":{"command":"pwd"},"description":"print cwd","tool_use_id":"call-1"}}'
read response
printf '%s\n' "$response" > "$(dirname "$0")/decision.json"
printf '%s\n' '{"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"done after approval"}]}}'
printf '%s\n' '{"type":"result","session_id":"sess-appr"}'
"#;
    let agent = fake_agent(dir.path(), body);
    let mut profile = card_profile();
    profile.extra.insert(
        "permissions".into(),
        json!({
            "defaultAccess": "workspace",
            "maxAccess": "workspace",
            "claude": { "permissionMode": "default" }
        }),
    );
    let (bridge, transport) = test_bridge(
        dir.path(),
        profile,
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        None,
    );

    bridge
        .handle_message(message("om_appr", "oc_flow", "run a command"))
        .await;

    // The approval card is a standalone normal card message.
    wait_for(&transport, Duration::from_secs(4), |frames| {
        frames.iter().any(|frame| {
            matches!(
                frame,
                Frame::Card { card, .. } if card_json(card).contains("approval:allow:req-1")
            )
        })
    })
    .await;
    let (approval_message_id, approval_card) = transport
        .frames()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Card {
                message_id, card, ..
            } if card_json(&card).contains("approval:allow:req-1") => Some((message_id, card)),
            _ => None,
        })
        .expect("approval card");
    let allow_button = approval_card["body"]["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|element| {
            element["tag"] == "button" && element["behaviors"][0]["value"]["decision"] == "allow"
        })
        .expect("allow button");
    let button_value = allow_button["behaviors"][0]["value"].clone();
    assert_eq!(button_value["operator"], "ou_user");
    assert_eq!(button_value["request_id"], "req-1");
    assert!(
        button_value["token"]
            .as_str()
            .is_some_and(|token| !token.is_empty())
    );

    let other_event = card_click(
        button_value.clone(),
        &approval_message_id,
        "oc_flow",
        "ou_someone_else",
    );
    assert_eq!(
        bridge.handle_card_action(&other_event).await.as_deref(),
        Some("只有发起本次任务的人可以处理授权。")
    );

    let event = card_click(button_value, &approval_message_id, "oc_flow", "ou_user");
    assert_eq!(
        bridge.handle_card_action(&event).await.as_deref(),
        Some("已收到你的选择。")
    );

    wait_for(&transport, Duration::from_secs(4), |frames| {
        frames.iter().any(|frame| {
            matches!(
                frame,
                Frame::UpdateCard { message_id, card }
                    if message_id == &approval_message_id
                        && card_json(card).contains("已允许")
            )
        })
    })
    .await;
    wait_for(&transport, Duration::from_secs(4), |frames| {
        stream_cards(frames)
            .last()
            .is_some_and(|card| card_json(card).contains("done after approval"))
    })
    .await;

    let decision = std::fs::read_to_string(dir.path().join("decision.json"))
        .expect("the fake agent recorded the control response");
    assert!(decision.contains("control_response"), "{decision}");
    assert!(decision.contains("\"behavior\":\"allow\""), "{decision}");
    assert!(decision.contains("updatedInput"), "{decision}");

    let updated = transport
        .frames()
        .into_iter()
        .filter_map(|frame| match frame {
            Frame::UpdateCard { message_id, card } if message_id == approval_message_id => {
                Some(card)
            }
            _ => None,
        })
        .next_back()
        .expect("the approval card was updated");
    assert!(
        !card_json(&updated).contains("__bridge_cb"),
        "the decided card has no live buttons: {updated}"
    );
}

#[tokio::test]
async fn approval_times_out_and_denies_the_tool() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"#!/bin/sh
read prompt
printf '%s\n' '{"type":"system","subtype":"init","session_id":"sess-timeout"}'
printf '%s\n' '{"type":"assistant","message":{"id":"m1","content":[{"type":"tool_use","id":"call-1","name":"Bash","input":{"command":"rm -rf /tmp/x"}}]}}'
printf '%s\n' '{"type":"control_request","request_id":"req-timeout","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"rm -rf /tmp/x"}}}'
read response
printf '%s\n' "$response" > "$(dirname "$0")/timeout-decision.json"
printf '%s\n' '{"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"denied by timeout"}]}}'
printf '%s\n' '{"type":"result","session_id":"sess-timeout"}'
"#;
    let agent = fake_agent(dir.path(), body);
    let mut profile = card_profile();
    profile.extra.insert(
        "permissions".into(),
        json!({
            "defaultAccess": "workspace",
            "maxAccess": "workspace",
            "claude": { "permissionMode": "default" }
        }),
    );
    let (bridge, transport) = test_bridge_with_safe_age(
        dir.path(),
        profile,
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        None,
        None,
        Some(Duration::from_millis(150)),
    );

    bridge
        .handle_message(message("om_timeout", "oc_flow", "clean up"))
        .await;

    wait_for(&transport, Duration::from_secs(4), |frames| {
        frames.iter().any(|frame| {
            matches!(
                frame,
                Frame::Card { card, .. } if card_json(card).contains("approval:allow:req-timeout")
            )
        })
    })
    .await;
    let approval_message_id = transport
        .frames()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Card {
                message_id, card, ..
            } if card_json(&card).contains("approval:allow:req-timeout") => Some(message_id),
            _ => None,
        })
        .expect("approval card");

    wait_for(&transport, Duration::from_secs(4), |frames| {
        frames.iter().any(|frame| {
            matches!(
                frame,
                Frame::UpdateCard { message_id, card }
                    if message_id == &approval_message_id
                        && card_json(card).contains("超时自动拒绝")
            )
        })
    })
    .await;
    wait_for(&transport, Duration::from_secs(4), |frames| {
        stream_cards(frames)
            .last()
            .is_some_and(|card| card_json(card).contains("denied by timeout"))
    })
    .await;

    let decision = std::fs::read_to_string(dir.path().join("timeout-decision.json"))
        .expect("the fake agent recorded the timeout denial");
    assert!(decision.contains("\"behavior\":\"deny\""), "{decision}");
    assert!(decision.contains("审批超时"), "{decision}");
}

/// Codex under workspace-write uses `codex app-server`; its command approval
/// request becomes the same approval card and the decision resumes the turn.
#[tokio::test]
async fn codex_app_server_approval_card_resumes_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"#!/usr/bin/env python3
import json
import os
import sys

here = os.path.dirname(os.path.abspath(__file__))
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        send({"id": req_id, "result": {"userAgent": "fake"}})
    elif method == "thread/start":
        send({"id": req_id, "result": {"thread": {"id": "thr_codex"}}})
    elif method == "turn/start":
        send({"id": req_id, "result": {"turn": {"id": "turn_1", "status": "inProgress", "items": []}}})
        send({"method": "item/started", "params": {"threadId": "thr_codex", "turnId": "turn_1", "item": {
            "id": "cmd_1", "type": "commandExecution", "command": "pwd", "cwd": "/work",
            "commandActions": [], "status": "inProgress"}}})
        send({"id": 77, "method": "item/commandExecution/requestApproval", "params": {
            "threadId": "thr_codex", "turnId": "turn_1", "itemId": "cmd_1",
            "command": "pwd", "cwd": "/work", "reason": "test approval"}})
    elif req_id == 77:
        with open(os.path.join(here, "codex-decision.json"), "w") as handle:
            json.dump(msg, handle)
        send({"method": "item/completed", "params": {"threadId": "thr_codex", "turnId": "turn_1", "item": {
            "id": "cmd_1", "type": "commandExecution", "command": "pwd", "cwd": "/work",
            "commandActions": [], "status": "completed", "aggregatedOutput": "/work\n", "exitCode": 0}}})
        send({"method": "item/agentMessage/delta", "params": {"threadId": "thr_codex", "turnId": "turn_1", "itemId": "m", "delta": "done after codex approval"}})
        send({"method": "item/completed", "params": {"threadId": "thr_codex", "turnId": "turn_1", "item": {
            "id": "m", "type": "agentMessage", "text": "done after codex approval"}}})
        send({"method": "turn/completed", "params": {"threadId": "thr_codex", "turn": {"id": "turn_1", "status": "completed", "items": []}}})
"#;
    let agent = fake_agent(dir.path(), body);
    let mut profile = card_profile();
    profile.agent_kind = AgentKind::Codex;
    profile.extra.insert(
        "permissions".into(),
        json!({
            "defaultAccess": "workspace",
            "maxAccess": "workspace"
        }),
    );
    let (bridge, transport) = test_bridge(
        dir.path(),
        profile,
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        None,
    );

    bridge
        .handle_message(message("om_codex", "oc_flow", "run pwd"))
        .await;

    wait_for(&transport, Duration::from_secs(4), |frames| {
        frames.iter().any(|frame| {
            matches!(
                frame,
                Frame::Card { card, .. } if card_json(card).contains("approval:allow:77")
            )
        })
    })
    .await;
    let (approval_message_id, approval_card) = transport
        .frames()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Card {
                message_id, card, ..
            } if card_json(&card).contains("approval:allow:77") => Some((message_id, card)),
            _ => None,
        })
        .expect("approval card");
    let button = approval_card["body"]["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|element| {
            element["tag"] == "button"
                && element["behaviors"][0]["value"]["decision"] == "allow_session"
        })
        .expect("session button");
    let event = card_click(
        button["behaviors"][0]["value"].clone(),
        &approval_message_id,
        "oc_flow",
        "ou_user",
    );
    assert_eq!(
        bridge.handle_card_action(&event).await.as_deref(),
        Some("已收到你的选择。")
    );

    wait_for(&transport, Duration::from_secs(4), |frames| {
        stream_cards(frames)
            .last()
            .is_some_and(|card| card_json(card).contains("done after codex approval"))
    })
    .await;
    let decision = std::fs::read_to_string(dir.path().join("codex-decision.json"))
        .expect("the fake app-server recorded the decision");
    assert!(decision.contains("acceptForSession"), "{decision}");
}

/// Claude AskUserQuestion is rendered as an option card and answered with
/// the CLI's `updatedInput.answers` shape.
#[tokio::test]
async fn question_card_answers_claude_ask_user_question() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"#!/bin/sh
read prompt
printf '%s\n' '{"type":"system","subtype":"init","session_id":"sess-q"}'
printf '%s\n' '{"type":"control_request","request_id":"req-q","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","display_name":"AskUserQuestion","input":{"questions":[{"question":"Which option?","header":"Choice","multiSelect":false,"options":[{"label":"Option A","description":"first"},{"label":"Option B","description":"second"}]}]},"tool_use_id":"call-q","requires_user_interaction":true}}'
read response
printf '%s\n' "$response" > "$(dirname "$0")/question-decision.json"
printf '%s\n' '{"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"done after answer"}]}}'
printf '%s\n' '{"type":"result","session_id":"sess-q"}'
"#;
    let agent = fake_agent(dir.path(), body);
    let mut profile = card_profile();
    profile.extra.insert(
        "permissions".into(),
        json!({
            "defaultAccess": "workspace",
            "maxAccess": "workspace",
            "claude": { "permissionMode": "default" }
        }),
    );
    let (bridge, transport) = test_bridge(
        dir.path(),
        profile,
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        None,
    );

    bridge
        .handle_message(message("om_question", "oc_flow", "ask me"))
        .await;

    wait_for(&transport, Duration::from_secs(4), |frames| {
        frames.iter().any(|frame| {
            matches!(
                frame,
                Frame::Card { card, .. } if card_json(card).contains("answer:req-q")
            )
        })
    })
    .await;
    let (question_message_id, question_card) = transport
        .frames()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Card {
                message_id, card, ..
            } if card_json(&card).contains("answer:req-q") => Some((message_id, card)),
            _ => None,
        })
        .expect("question card");
    let option = question_card["body"]["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|element| {
            element["tag"] == "button"
                && element["behaviors"][0]["value"]["question_index"] == 0
                && element["behaviors"][0]["value"]["option_index"] == 0
        })
        .expect("first option");
    let event = card_click(
        option["behaviors"][0]["value"].clone(),
        &question_message_id,
        "oc_flow",
        "ou_user",
    );
    assert_eq!(
        bridge.handle_card_action(&event).await.as_deref(),
        Some("已记录选择。")
    );

    wait_for(&transport, Duration::from_secs(4), |frames| {
        stream_cards(frames)
            .last()
            .is_some_and(|card| card_json(card).contains("done after answer"))
    })
    .await;
    let decision = std::fs::read_to_string(dir.path().join("question-decision.json"))
        .expect("the fake agent recorded the answer");
    assert!(decision.contains("control_response"), "{decision}");
    assert!(decision.contains("\"answers\""), "{decision}");
    assert!(decision.contains("Option A"), "{decision}");
}

#[tokio::test]
async fn question_card_answers_codex_request_user_input() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"#!/usr/bin/env python3
import json
import os
import sys

here = os.path.dirname(os.path.abspath(__file__))
def send(obj):
    sys.stdout.write(json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        send({"id": req_id, "result": {"userAgent": "fake"}})
    elif method == "thread/start":
        send({"id": req_id, "result": {"thread": {"id": "thr_question"}}})
    elif method == "turn/start":
        send({"id": req_id, "result": {"turn": {"id": "turn_q", "status": "inProgress", "items": []}}})
        send({"id": 88, "method": "item/tool/requestUserInput", "params": {
            "threadId": "thr_question", "turnId": "turn_q", "itemId": "item_q",
            "questions": [{"id": "q1", "header": "Choice", "question": "Pick one",
                "isOther": False, "isSecret": False,
                "options": [{"label": "A", "description": "first"}, {"label": "B", "description": "second"}]}]}})
    elif req_id == 88:
        with open(os.path.join(here, "codex-question.json"), "w") as handle:
            json.dump(msg, handle)
        send({"method": "item/agentMessage/delta", "params": {"threadId": "thr_question", "turnId": "turn_q", "itemId": "m", "delta": "done after codex question"}})
        send({"method": "item/completed", "params": {"threadId": "thr_question", "turnId": "turn_q", "item": {"id": "m", "type": "agentMessage", "text": "done after codex question"}}})
        send({"method": "turn/completed", "params": {"threadId": "thr_question", "turn": {"id": "turn_q", "status": "completed", "items": []}}})
"#;
    let agent = fake_agent(dir.path(), body);
    let mut profile = card_profile();
    profile.agent_kind = AgentKind::Codex;
    profile.extra.insert(
        "permissions".into(),
        json!({
            "defaultAccess": "workspace",
            "maxAccess": "workspace"
        }),
    );
    let (bridge, transport) = test_bridge(
        dir.path(),
        profile,
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        None,
    );

    bridge
        .handle_message(message("om_codex_q", "oc_flow", "ask me"))
        .await;

    wait_for(&transport, Duration::from_secs(4), |frames| {
        frames.iter().any(|frame| {
            matches!(
                frame,
                Frame::Card { card, .. } if card_json(card).contains("answer:88")
            )
        })
    })
    .await;
    let (question_message_id, question_card) = transport
        .frames()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Card {
                message_id, card, ..
            } if card_json(&card).contains("answer:88") => Some((message_id, card)),
            _ => None,
        })
        .expect("question card");
    let option = question_card["body"]["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|element| {
            element["tag"] == "button"
                && element["behaviors"][0]["value"]["question_index"] == 0
                && element["behaviors"][0]["value"]["option_index"] == 0
        })
        .expect("first option");
    let event = card_click(
        option["behaviors"][0]["value"].clone(),
        &question_message_id,
        "oc_flow",
        "ou_user",
    );
    assert_eq!(
        bridge.handle_card_action(&event).await.as_deref(),
        Some("已记录选择。")
    );

    wait_for(&transport, Duration::from_secs(4), |frames| {
        stream_cards(frames)
            .last()
            .is_some_and(|card| card_json(card).contains("done after codex question"))
    })
    .await;
    let decision = std::fs::read_to_string(dir.path().join("codex-question.json"))
        .expect("the fake app-server recorded the answer");
    assert!(decision.contains("answers"), "{decision}");
    assert!(decision.contains("q1"), "{decision}");
    assert!(decision.contains('A'), "{decision}");
}

#[tokio::test]
async fn session_approval_allows_with_updated_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"#!/bin/sh
read prompt
printf '%s\n' '{"type":"system","subtype":"init","session_id":"sess-session"}'
printf '%s\n' '{"type":"control_request","request_id":"req-session","request":{"subtype":"can_use_tool","tool_name":"Bash","display_name":"Bash","input":{"command":"pwd"},"tool_use_id":"call-session","permission_suggestions":[{"type":"setMode","mode":"acceptEdits","destination":"session"}]}}'
read response
printf '%s\n' "$response" > "$(dirname "$0")/session-decision.json"
printf '%s\n' '{"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"done after session allow"}]}}'
printf '%s\n' '{"type":"result","session_id":"sess-session"}'
"#;
    let agent = fake_agent(dir.path(), body);
    let mut profile = card_profile();
    profile.extra.insert(
        "permissions".into(),
        json!({
            "defaultAccess": "workspace",
            "maxAccess": "workspace",
            "claude": { "permissionMode": "default" }
        }),
    );
    let (bridge, transport) = test_bridge(
        dir.path(),
        profile,
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        None,
    );

    bridge
        .handle_message(message("om_session", "oc_flow", "allow session"))
        .await;

    wait_for(&transport, Duration::from_secs(4), |frames| {
        frames.iter().any(|frame| {
            matches!(
                frame,
                Frame::Card { card, .. } if card_json(card).contains("approval:allow_session:req-session")
            )
        })
    })
    .await;
    let (approval_message_id, approval_card) = transport
        .frames()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Card {
                message_id, card, ..
            } if card_json(&card).contains("approval:allow_session:req-session") => {
                Some((message_id, card))
            }
            _ => None,
        })
        .expect("session approval card");
    let button = approval_card["body"]["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|element| element["behaviors"][0]["value"]["decision"] == "allow_session")
        .expect("session button");
    let event = card_click(
        button["behaviors"][0]["value"].clone(),
        &approval_message_id,
        "oc_flow",
        "ou_user",
    );
    assert_eq!(
        bridge.handle_card_action(&event).await.as_deref(),
        Some("已收到你的选择。")
    );

    wait_for(&transport, Duration::from_secs(4), |frames| {
        stream_cards(frames)
            .last()
            .is_some_and(|card| card_json(card).contains("done after session allow"))
    })
    .await;
    let decision = std::fs::read_to_string(dir.path().join("session-decision.json"))
        .expect("the fake agent recorded the session response");
    assert!(decision.contains("updatedPermissions"), "{decision}");
    assert!(decision.contains("acceptEdits"), "{decision}");
}

#[tokio::test]
async fn question_card_supports_multi_select_and_submit() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"#!/bin/sh
read prompt
printf '%s\n' '{"type":"system","subtype":"init","session_id":"sess-multi"}'
printf '%s\n' '{"type":"control_request","request_id":"req-multi","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","display_name":"AskUserQuestion","input":{"questions":[{"question":"Pick any","header":"Multi","multiSelect":true,"options":[{"label":"A","description":"first"},{"label":"B","description":"second"}]}]},"requires_user_interaction":true}}'
read response
printf '%s\n' "$response" > "$(dirname "$0")/multi-decision.json"
printf '%s\n' '{"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"done after multi"}]}}'
printf '%s\n' '{"type":"result","session_id":"sess-multi"}'
"#;
    let agent = fake_agent(dir.path(), body);
    let mut profile = card_profile();
    profile.extra.insert(
        "permissions".into(),
        json!({
            "defaultAccess": "workspace",
            "maxAccess": "workspace",
            "claude": { "permissionMode": "default" }
        }),
    );
    let (bridge, transport) = test_bridge(
        dir.path(),
        profile,
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        None,
    );
    bridge
        .handle_message(message("om_multi", "oc_flow", "ask multi"))
        .await;

    wait_for(&transport, Duration::from_secs(4), |frames| {
        frames.iter().any(|frame| {
            matches!(
                frame,
                Frame::Card { card, .. } if card_json(card).contains("answer:req-multi")
            )
        })
    })
    .await;
    let (message_id, card) = transport
        .frames()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Card {
                message_id, card, ..
            } if card_json(&card).contains("answer:req-multi") => Some((message_id, card)),
            _ => None,
        })
        .expect("question card");
    let option_value = |card: &Value, index: u64| {
        card["body"]["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|element| {
                element["tag"] == "button"
                    && element["behaviors"][0]["value"]["option_index"] == index
                    && element["behaviors"][0]["value"]["submit"] == false
            })
            .map(|element| element["behaviors"][0]["value"].clone())
            .expect("option button")
    };
    for index in [0, 1] {
        let event = card_click(
            option_value(&card, index),
            &message_id,
            "oc_flow",
            "ou_user",
        );
        assert_eq!(
            bridge.handle_card_action(&event).await.as_deref(),
            Some("已记录选择。")
        );
    }
    wait_for(&transport, Duration::from_secs(4), |frames| {
        frames.iter().any(|frame| {
            matches!(
                frame,
                Frame::UpdateCard { message_id: id, card }
                    if id == &message_id
                        && card_json(card).contains("\"submit\":true")
            )
        })
    })
    .await;
    let updated = transport
        .frames()
        .into_iter()
        .filter_map(|frame| match frame {
            Frame::UpdateCard {
                message_id: id,
                card,
            } if id == message_id => Some(card),
            _ => None,
        })
        .next_back()
        .expect("updated question card");
    let submit = updated["body"]["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|element| {
            element["tag"] == "button" && element["behaviors"][0]["value"]["submit"] == true
        })
        .expect("submit button");
    let event = card_click(
        submit["behaviors"][0]["value"].clone(),
        &message_id,
        "oc_flow",
        "ou_user",
    );
    assert_eq!(
        bridge.handle_card_action(&event).await.as_deref(),
        Some("已提交。")
    );
    wait_for(&transport, Duration::from_secs(4), |frames| {
        stream_cards(frames)
            .last()
            .is_some_and(|card| card_json(card).contains("done after multi"))
    })
    .await;
    let decision = std::fs::read_to_string(dir.path().join("multi-decision.json"))
        .expect("the fake agent recorded the multi answer");
    assert!(decision.contains("A"), "{decision}");
    assert!(decision.contains("B"), "{decision}");
}

#[tokio::test]
async fn question_card_collects_free_text_in_a_form() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"#!/bin/sh
read prompt
printf '%s\n' '{"type":"system","subtype":"init","session_id":"sess-text"}'
printf '%s\n' '{"type":"control_request","request_id":"req-free","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","display_name":"AskUserQuestion","input":{"questions":[{"question":"What should I name it?","header":"Name","multiSelect":false,"options":[]}]},"requires_user_interaction":true}}'
read response
printf '%s\n' "$response" > "$(dirname "$0")/free-decision.json"
printf '%s\n' '{"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"done after free text"}]}}'
printf '%s\n' '{"type":"result","session_id":"sess-text"}'
"#;
    let agent = fake_agent(dir.path(), body);
    let mut profile = card_profile();
    profile.extra.insert(
        "permissions".into(),
        json!({
            "defaultAccess": "workspace",
            "maxAccess": "workspace",
            "claude": { "permissionMode": "default" }
        }),
    );
    let (bridge, transport) = test_bridge(
        dir.path(),
        profile,
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        None,
    );
    bridge
        .handle_message(message("om_free", "oc_flow", "name it"))
        .await;

    wait_for(&transport, Duration::from_secs(4), |frames| {
        frames.iter().any(|frame| match frame {
            Frame::Card { card, .. } => {
                let text = card_json(card);
                text.contains("\"tag\":\"form\"") && text.contains("answer:req-free")
            }
            _ => false,
        })
    })
    .await;
    let (message_id, card) = transport
        .frames()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Card {
                message_id, card, ..
            } if card_json(&card).contains("answer:req-free") => Some((message_id, card)),
            _ => None,
        })
        .expect("text question card");
    let form = card["body"]["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|element| element["tag"] == "form")
        .expect("question form");
    let submit = form["elements"]
        .as_array()
        .expect("form elements")
        .iter()
        .find(|element| element["behaviors"][0]["value"]["submit"] == true)
        .expect("form submit button");
    let mut event = card_click(
        submit["behaviors"][0]["value"].clone(),
        &message_id,
        "oc_flow",
        "ou_user",
    );
    event.action.form_value = Some(json!({ "q_0": "project-x" }));
    assert_eq!(
        bridge.handle_card_action(&event).await.as_deref(),
        Some("已提交。")
    );

    wait_for(&transport, Duration::from_secs(4), |frames| {
        stream_cards(frames)
            .last()
            .is_some_and(|card| card_json(card).contains("done after free text"))
    })
    .await;
    let decision = std::fs::read_to_string(dir.path().join("free-decision.json"))
        .expect("the fake agent recorded the free-text answer");
    assert!(decision.contains("project-x"), "{decision}");
}

#[tokio::test]
async fn question_card_mixes_options_and_free_text() {
    let dir = tempfile::tempdir().unwrap();
    let body = r#"#!/bin/sh
read prompt
printf '%s\n' '{"type":"system","subtype":"init","session_id":"sess-hybrid"}'
printf '%s\n' '{"type":"control_request","request_id":"req-hybrid","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","display_name":"AskUserQuestion","input":{"questions":[{"question":"Pick A or B","header":"Q1","multiSelect":false,"isOther":true,"options":[{"label":"A","description":"first"},{"label":"B","description":"second"}]},{"question":"Pick C or D, or type one","header":"Q2","multiSelect":false,"isOther":true,"options":[{"label":"C","description":"third"},{"label":"D","description":"fourth"}]},{"question":"Free text please","header":"Q3","multiSelect":false,"options":[]}]},"requires_user_interaction":true}}'
read response
printf '%s\n' "$response" > "$(dirname "$0")/hybrid-decision.json"
printf '%s\n' '{"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"done after hybrid"}]}}'
printf '%s\n' '{"type":"result","session_id":"sess-hybrid"}'
"#;
    let agent = fake_agent(dir.path(), body);
    let mut profile = card_profile();
    profile.extra.insert(
        "permissions".into(),
        json!({
            "defaultAccess": "workspace",
            "maxAccess": "workspace",
            "claude": { "permissionMode": "default" }
        }),
    );
    let (bridge, transport) = test_bridge(
        dir.path(),
        profile,
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        None,
    );
    bridge
        .handle_message(message("om_hybrid", "oc_flow", "mixed"))
        .await;

    wait_for(&transport, Duration::from_secs(4), |frames| {
        frames.iter().any(|frame| match frame {
            Frame::Card { card, .. } => card_json(card).contains("answer:req-hybrid"),
            _ => false,
        })
    })
    .await;
    let (message_id, card) = transport
        .frames()
        .into_iter()
        .find_map(|frame| match frame {
            Frame::Card {
                message_id, card, ..
            } if card_json(&card).contains("answer:req-hybrid") => Some((message_id, card)),
            _ => None,
        })
        .expect("hybrid question card");
    let option = card["body"]["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|element| {
            element["behaviors"][0]["value"]["question_index"] == 0
                && element["behaviors"][0]["value"]["option_index"] == 0
                && element["behaviors"][0]["value"]["submit"] == false
        })
        .expect("first option button");
    let event = card_click(
        option["behaviors"][0]["value"].clone(),
        &message_id,
        "oc_flow",
        "ou_user",
    );
    assert_eq!(
        bridge.handle_card_action(&event).await.as_deref(),
        Some("已记录选择。")
    );

    let form = card["body"]["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|element| element["tag"] == "form")
        .expect("hybrid form");
    let submit = form["elements"]
        .as_array()
        .expect("form elements")
        .iter()
        .find(|element| element["behaviors"][0]["value"]["submit"] == true)
        .expect("hybrid submit");
    let mut event = card_click(
        submit["behaviors"][0]["value"].clone(),
        &message_id,
        "oc_flow",
        "ou_user",
    );
    event.action.form_value = Some(json!({ "q_0": "", "q_1": "custom", "q_2": "free" }));
    assert_eq!(
        bridge.handle_card_action(&event).await.as_deref(),
        Some("已提交。")
    );

    wait_for(&transport, Duration::from_secs(4), |frames| {
        stream_cards(frames)
            .last()
            .is_some_and(|card| card_json(card).contains("done after hybrid"))
    })
    .await;
    let decision = std::fs::read_to_string(dir.path().join("hybrid-decision.json"))
        .expect("the fake agent recorded the hybrid answer");
    assert!(decision.contains("A"), "{decision}");
    assert!(decision.contains("custom"), "{decision}");
    assert!(decision.contains("free"), "{decision}");
}

fn simple_fake_agent_body() -> String {
    format!(
        "#!/bin/sh\n\
         cat > /dev/null\n\
         printf '%s\\n' '{}'\n\
         printf '%s\\n' '{}'\n\
         printf '%s\\n' '{}'\n",
        claude_init("sess-multi"),
        assistant_text("m1", "fake ok"),
        json!({
            "type": "result",
            "session_id": "sess-multi",
            "usage": { "input_tokens": 1, "output_tokens": 1 }
        })
    )
}

#[tokio::test]
async fn two_scopes_keep_their_own_effective_agent_model_and_effort() {
    let dir = tempfile::tempdir().unwrap();
    let agent = fake_agent(dir.path(), &simple_fake_agent_body());
    let (bridge, transport) = test_bridge(
        dir.path(),
        card_profile(),
        agent.clone(),
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        None,
    );

    bridge
        .scope_settings_store()
        .set(
            "oc_claude",
            ScopeSettings {
                agent_id: Some(AgentKind::Claude),
                model: Some("claude-opus-4-8".into()),
                effort: Some("high".into()),
                ..ScopeSettings::default()
            },
        )
        .await
        .unwrap();
    bridge
        .scope_settings_store()
        .set(
            "oc_codex",
            ScopeSettings {
                agent_id: Some(AgentKind::Codex),
                model: Some("gpt-5-codex".into()),
                effort: Some("medium".into()),
                ..ScopeSettings::default()
            },
        )
        .await
        .unwrap();

    let claude_requests = Arc::new(Mutex::new(Vec::new()));
    let codex_requests = Arc::new(Mutex::new(Vec::new()));
    let closes = Arc::new(AtomicUsize::new(0));
    bridge.agent_registry().register(Arc::new(RecordingAdapter {
        kind: AgentKind::Claude,
        binary: agent.clone(),
        requests: Arc::clone(&claude_requests),
        closes: Arc::clone(&closes),
    }));
    bridge.agent_registry().register(Arc::new(RecordingAdapter {
        kind: AgentKind::Codex,
        binary: agent.clone(),
        requests: Arc::clone(&codex_requests),
        closes: Arc::clone(&closes),
    }));

    bridge
        .handle_message(message("om_c1", "oc_claude", "hello claude"))
        .await;
    wait_for(&transport, Duration::from_secs(6), |frames| {
        stream_card_text(frames).iter().any(|text| {
            text.contains("fake ok") && text.contains("已完成") && text.contains("Claude Code")
        })
    })
    .await;

    bridge
        .handle_message(message("om_x1", "oc_codex", "hello codex"))
        .await;
    wait_for(&transport, Duration::from_secs(6), |frames| {
        stream_card_text(frames).iter().any(|text| {
            text.contains("fake ok") && text.contains("已完成") && text.contains("Codex")
        })
    })
    .await;

    let claude = claude_requests.lock().unwrap();
    assert_eq!(claude.len(), 1, "one Claude run expected");
    assert_eq!(claude[0].kind, AgentKind::Claude);
    assert_eq!(claude[0].model.as_deref(), Some("claude-opus-4-8"));
    assert_eq!(claude[0].effort.as_deref(), Some("high"));

    let codex = codex_requests.lock().unwrap();
    assert_eq!(codex.len(), 1, "one Codex run expected");
    assert_eq!(codex[0].kind, AgentKind::Codex);
    assert_eq!(codex[0].model.as_deref(), Some("gpt-5-codex"));
    assert_eq!(codex[0].effort.as_deref(), Some("medium"));
}

#[tokio::test]
async fn legacy_workspace_and_session_files_migrate_and_resume() {
    let dir = tempfile::tempdir().unwrap();
    let legacy_cwd = dir.path().join("legacy-work");
    std::fs::create_dir_all(&legacy_cwd).unwrap();
    let legacy_cwd_str = legacy_cwd.to_string_lossy().into_owned();
    let paths = AppPaths::resolve(dir.path(), "test").expect("app paths");
    std::fs::create_dir_all(&paths.profile_dir).unwrap();
    std::fs::write(
        &paths.workspaces_file,
        serde_json::to_vec(&json!({
            "chats": { "oc_legacy": { "cwd": legacy_cwd_str } },
            "named": { "legacy-project": legacy_cwd_str }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        &paths.sessions_file,
        serde_json::to_vec(&json!({
            "oc_legacy": {
                "sessionId": "sess-legacy",
                "cwd": legacy_cwd_str,
                "updatedAt": 1
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let agent = fake_agent(dir.path(), &simple_fake_agent_body());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (bridge, transport) = test_bridge(
        dir.path(),
        card_profile(),
        agent.clone(),
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        None,
    );

    let project = bridge
        .projects_store()
        .get("legacy-project")
        .await
        .expect("legacy workspace alias migrated to a project");
    assert_eq!(project.path, legacy_cwd_str);
    assert_eq!(
        bridge
            .scope_settings_store()
            .get("oc_legacy")
            .await
            .and_then(|settings| settings.cwd.clone()),
        Some(legacy_cwd_str.clone())
    );
    let migrated_sessions = SessionStore::load(&paths.sessions_file).expect("sessions load");
    assert_eq!(
        migrated_sessions
            .raw("oc_legacy")
            .and_then(|entry| entry.agent_id),
        Some(AgentKind::Claude),
        "legacy agent-less session is bound to the default agent"
    );

    bridge.agent_registry().register(Arc::new(RecordingAdapter {
        kind: AgentKind::Claude,
        binary: agent,
        requests: Arc::clone(&requests),
        closes: Arc::new(AtomicUsize::new(0)),
    }));
    bridge
        .handle_message(message("om_legacy", "oc_legacy", "recover"))
        .await;
    wait_for(&transport, Duration::from_secs(6), |frames| {
        stream_card_text(frames)
            .iter()
            .any(|text| text.contains("fake ok") && text.contains("已完成"))
    })
    .await;

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].kind, AgentKind::Claude);
    assert_eq!(requests[0].cwd, legacy_cwd);
    assert_eq!(
        requests[0].session_id.as_deref(),
        Some("sess-legacy"),
        "the migrated legacy session must be resumed"
    );
}

#[tokio::test]
async fn shutdown_agents_closes_every_registered_adapter() {
    let dir = tempfile::tempdir().unwrap();
    let (bridge, _transport) = test_bridge(
        dir.path(),
        card_profile(),
        PathBuf::from("/nonexistent/fake-agent"),
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        None,
    );
    let claude_closes = Arc::new(AtomicUsize::new(0));
    let codex_closes = Arc::new(AtomicUsize::new(0));
    bridge.agent_registry().register(Arc::new(RecordingAdapter {
        kind: AgentKind::Claude,
        binary: PathBuf::from("/nonexistent/claude"),
        requests: Arc::new(Mutex::new(Vec::new())),
        closes: Arc::clone(&claude_closes),
    }));
    bridge.agent_registry().register(Arc::new(RecordingAdapter {
        kind: AgentKind::Codex,
        binary: PathBuf::from("/nonexistent/codex"),
        requests: Arc::new(Mutex::new(Vec::new())),
        closes: Arc::clone(&codex_closes),
    }));

    bridge.shutdown_agents().await;
    assert_eq!(claude_closes.load(Ordering::SeqCst), 1);
    assert_eq!(codex_closes.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------
// /new session wizard + ChatProvisioner integration tests
// ---------------------------------------------------------------------------

#[derive(Default)]
struct SessionFakeProvisionerState {
    calls: Vec<(String, Vec<String>)>,
    fail_with: Option<String>,
    next_id: usize,
}

#[derive(Clone, Default)]
struct SessionFakeProvisioner {
    state: Arc<Mutex<SessionFakeProvisionerState>>,
}

impl SessionFakeProvisioner {
    fn calls(&self) -> Vec<(String, Vec<String>)> {
        self.state.lock().expect("provisioner state").calls.clone()
    }

    fn set_failure(&self, error: Option<&str>) {
        self.state.lock().expect("provisioner state").fail_with = error.map(str::to_string);
    }
}

#[async_trait]
impl ChatProvisioner for SessionFakeProvisioner {
    async fn create_group(
        &self,
        name: &str,
        member_open_ids: &[String],
    ) -> Result<ChatInfo, ChatProvisionError> {
        let mut state = self.state.lock().expect("provisioner state");
        state
            .calls
            .push((name.to_string(), member_open_ids.to_vec()));
        if let Some(error) = state.fail_with.clone() {
            return Err(ChatProvisionError::Failed(error));
        }
        state.next_id += 1;
        Ok(ChatInfo {
            chat_id: format!("oc_new_{}", state.next_id),
            name: name.to_string(),
        })
    }
}

struct SessionUnavailableAdapter {
    kind: AgentKind,
}

#[async_trait]
impl AgentAdapter for SessionUnavailableAdapter {
    fn kind(&self) -> AgentKind {
        self.kind
    }

    async fn availability(&self) -> AgentAvailability {
        AgentAvailability::unavailable("未安装测试二进制")
    }

    async fn capabilities(&self, _project: Option<&Path>) -> AgentCapabilities {
        AgentCapabilities::from_availability(
            self.kind,
            &AgentAvailability::unavailable("未安装测试二进制"),
        )
    }

    async fn start_run(&self, _request: AgentRunRequest) -> anyhow::Result<AgentProcess> {
        anyhow::bail!("unavailable test adapter must not start runs")
    }

    async fn close(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

struct SessionMutableCapsAdapter {
    kind: AgentKind,
    caps: Arc<Mutex<AgentCapabilities>>,
}

#[async_trait]
impl AgentAdapter for SessionMutableCapsAdapter {
    fn kind(&self) -> AgentKind {
        self.kind
    }

    async fn availability(&self) -> AgentAvailability {
        AgentAvailability::available(PathBuf::from("/fake/session-agent"))
    }

    async fn capabilities(&self, _project: Option<&Path>) -> AgentCapabilities {
        self.caps.lock().expect("caps").clone()
    }

    async fn start_run(&self, _request: AgentRunRequest) -> anyhow::Result<AgentProcess> {
        anyhow::bail!("mutable caps adapter must not start runs")
    }

    async fn close(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

fn session_profile_with(agents: Vec<AgentKind>) -> ProfileConfig {
    let mut profile = card_profile();
    profile.agents = Some(larkline_core::AgentsConfig {
        enabled: Some(agents),
        ..Default::default()
    });
    profile
}

fn session_bridge_with_profile(
    root: &Path,
    profile: ProfileConfig,
    provisioner: SessionFakeProvisioner,
) -> (Arc<Bridge>, FakeTransport) {
    let paths = AppPaths::resolve(root, "test").expect("app paths");
    std::fs::create_dir_all(&paths.profile_dir).expect("profile dir");
    let agent = fake_agent(root, &simple_fake_agent_body());
    build_test_bridge(
        root,
        profile,
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        Arc::new(NoopReaction),
        Arc::new(provisioner),
        None,
        None,
        None,
    )
}

fn session_bridge(
    root: &Path,
    provisioner: SessionFakeProvisioner,
) -> (Arc<Bridge>, FakeTransport) {
    session_bridge_with_profile(
        root,
        session_profile_with(vec![AgentKind::Claude]),
        provisioner,
    )
}

fn new_session_card_action(
    value: Value,
    form_value: Option<Value>,
    chat_id: &str,
    message_id: Option<&str>,
    clicker: &str,
) -> CardActionEvent {
    CardActionEvent {
        operator: CardActionOperator {
            tenant_key: None,
            user_id: None,
            open_id: Some(clicker.to_string()),
            union_id: None,
        },
        action: CardActionPayload {
            value,
            form_value,
            raw: Value::Null,
        },
        card_context: Some(CardActionContext {
            url: None,
            preview_token: None,
            open_message_id: message_id.map(str::to_string),
            open_chat_id: Some(chat_id.to_string()),
            raw: Value::Null,
        }),
        raw: Value::Null,
    }
}

fn collect_session_callbacks(value: &Value, out: &mut Vec<Value>) {
    match value {
        Value::Object(map) => {
            if map.get("__bridge_cb").and_then(Value::as_bool) == Some(true) {
                out.push(Value::Object(map.clone()));
            }
            for child in map.values() {
                collect_session_callbacks(child, out);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_session_callbacks(child, out);
            }
        }
        _ => {}
    }
}

fn session_callbacks(card: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    collect_session_callbacks(card, &mut out);
    out
}

fn session_callback_eq(card: &Value, action: &str) -> Value {
    session_callbacks(card)
        .into_iter()
        .find(|value| value["action"].as_str() == Some(action))
        .unwrap_or_else(|| panic!("missing callback action {action}: {card}"))
}

fn session_callback_contains(card: &Value, needle: &str) -> Value {
    session_callbacks(card)
        .into_iter()
        .find(|value| {
            value["action"]
                .as_str()
                .is_some_and(|action| action.contains(needle))
        })
        .unwrap_or_else(|| panic!("missing callback containing {needle}: {card}"))
}

fn last_session_updated_card(transport: &FakeTransport, message_id: &str) -> Value {
    transport
        .frames()
        .iter()
        .rev()
        .find_map(|frame| match frame {
            Frame::UpdateCard {
                message_id: id,
                card,
            } if id == message_id => Some(card.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no card update for {message_id}"))
}

fn session_context(scope: &str, message_id: &str, operator: &str) -> NewSessionContext {
    NewSessionContext {
        scope: scope.to_string(),
        chat_id: scope.to_string(),
        source_message_id: Some(message_id.to_string()),
        operator: operator.to_string(),
    }
}

fn session_text_frames(frames: &[Frame], chat_id: &str) -> Vec<String> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::Text {
                chat_id: chat,
                text,
            } if chat == chat_id => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn session_sent_cards(frames: &[Frame], chat_id: &str) -> Vec<Value> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::Card {
                chat_id: chat,
                card,
                ..
            } if chat == chat_id => Some(card.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn new_session_wizard_flow_creates_once_and_writes_settings() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("repo one");
    std::fs::create_dir_all(&project_dir).unwrap();
    let project_dir_text = project_dir.to_string_lossy().to_string();
    let canonical = project_dir
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let provisioner = SessionFakeProvisioner::default();
    let (bridge, transport) = session_bridge(dir.path(), provisioner.clone());
    let context = session_context("oc_src", "om_src", "ou_alice");
    let opened = bridge
        .open_new_session_wizard(context)
        .await
        .expect("wizard opened");

    let frames = transport.frames();
    let step1 = frames
        .iter()
        .find_map(|frame| match frame {
            Frame::Card {
                chat_id,
                message_id,
                card,
            } if chat_id == "oc_src" && message_id == &opened.message_id => Some(card.clone()),
            _ => None,
        })
        .expect("step 1 card");
    let step1_text = serde_json::to_string(&step1).unwrap();
    assert!(step1_text.contains("第 1 步"), "{step1_text}");
    let callbacks = session_callbacks(&step1);
    assert!(!callbacks.is_empty());
    assert!(callbacks.iter().all(|value| {
        value["scope"] == "oc_src"
            && value["operator"] == "ou_alice"
            && value["request_id"] == opened.request_id
            && value["token"]
                .as_str()
                .is_some_and(|token| token.len() == 64)
    }));

    let next_callback =
        session_callback_eq(&step1, &format!("new_session:next:{}", opened.request_id));
    let next_event = new_session_card_action(
        next_callback,
        Some(json!({
            "group_name": "custom-chat",
            "project": project_dir_text,
            "project_name": "myproj",
        })),
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    let toast = bridge.handle_card_action(&next_event).await;
    assert_eq!(toast.as_deref(), Some("请选择模型与思考强度。"));

    let step2 = last_session_updated_card(&transport, &opened.message_id);
    let step2_text = serde_json::to_string(&step2).unwrap();
    assert!(step2_text.contains("第 2 步"), "{step2_text}");
    assert!(step2_text.contains("custom-chat"), "{step2_text}");
    assert!(step2_text.contains("myproj"), "{step2_text}");

    // Back keeps selections, and next with no form values reuses them.
    let back_callback =
        session_callback_eq(&step2, &format!("new_session:back:{}", opened.request_id));
    let back_event = new_session_card_action(
        back_callback,
        None,
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    assert_eq!(
        bridge.handle_card_action(&back_event).await.as_deref(),
        Some("已返回上一步。")
    );
    let back_step1 = last_session_updated_card(&transport, &opened.message_id);
    assert!(
        serde_json::to_string(&back_step1)
            .unwrap()
            .contains("第 1 步")
    );
    let next_again = session_callback_eq(
        &back_step1,
        &format!("new_session:next:{}", opened.request_id),
    );
    let next_again_event = new_session_card_action(
        next_again,
        Some(json!({})),
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    assert_eq!(
        bridge
            .handle_card_action(&next_again_event)
            .await
            .as_deref(),
        Some("请选择模型与思考强度。")
    );
    let step2 = last_session_updated_card(&transport, &opened.message_id);

    let model_callback = session_callback_eq(
        &step2,
        &format!(
            "new_session:select_model:{}:claude-sonnet-5",
            opened.request_id
        ),
    );
    let model_event = new_session_card_action(
        model_callback,
        None,
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    assert_eq!(
        bridge.handle_card_action(&model_event).await.as_deref(),
        Some("已选择模型。")
    );
    let step2 = last_session_updated_card(&transport, &opened.message_id);
    let effort_callback = session_callback_eq(
        &step2,
        &format!("new_session:select_effort:{}:high", opened.request_id),
    );
    let effort_event = new_session_card_action(
        effort_callback,
        None,
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    assert_eq!(
        bridge.handle_card_action(&effort_event).await.as_deref(),
        Some("已选择思考强度。")
    );
    let step2 = last_session_updated_card(&transport, &opened.message_id);
    let confirm_callback = session_callback_eq(
        &step2,
        &format!("new_session:confirm:{}", opened.request_id),
    );
    let first_click = new_session_card_action(
        confirm_callback.clone(),
        None,
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    let second_click = new_session_card_action(
        confirm_callback.clone(),
        None,
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    let (first, second) = tokio::join!(
        bridge.handle_card_action(&first_click),
        bridge.handle_card_action(&second_click)
    );
    assert!(
        first.as_deref() == Some("会话已创建。") || second.as_deref() == Some("会话已创建。"),
        "one click creates: {first:?} / {second:?}"
    );
    let other = if first.as_deref() == Some("会话已创建。") {
        second
    } else {
        first
    };
    assert!(
        other
            .as_deref()
            .is_some_and(|text| text.contains("请勿重复") || text.contains("稍候")),
        "duplicate click is rejected: {other:?}"
    );
    let late_click = new_session_card_action(
        confirm_callback,
        None,
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    assert_eq!(
        bridge.handle_card_action(&late_click).await.as_deref(),
        Some("会话已创建，请勿重复操作。")
    );

    let calls = provisioner.calls();
    assert_eq!(calls.len(), 1, "create_group must run exactly once");
    assert_eq!(calls[0].0, "custom-chat");
    assert_eq!(calls[0].1, vec!["ou_alice".to_string()]);

    let settings = bridge
        .scope_settings_store()
        .get("oc_new_1")
        .await
        .expect("scope settings written");
    assert_eq!(settings.project_name.as_deref(), Some("myproj"));
    assert_eq!(settings.cwd.as_deref(), Some(canonical.as_str()));
    assert_eq!(settings.agent_id, Some(AgentKind::Claude));
    assert_eq!(settings.model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(settings.effort.as_deref(), Some("high"));
    assert_eq!(settings.created_by.as_deref(), Some("ou_alice"));
    assert!(settings.created_at.unwrap_or_default() > 0);

    let paths = AppPaths::resolve(dir.path(), "test").expect("paths");
    let workspaces =
        larkline_persistence::WorkspaceStore::load(&paths.workspaces_file).expect("workspaces");
    assert_eq!(workspaces.cwd_for("oc_new_1"), Some(canonical.as_str()));
    {
        let projects = bridge.projects_store();
        let saved = projects.get("myproj").await.expect("project saved");
        assert_eq!(saved.realpath, canonical);
        assert!(
            saved.path == project_dir_text || saved.path == canonical,
            "unexpected saved project path: {}",
            saved.path
        );
    }

    let frames = transport.frames();
    let welcome = session_sent_cards(&frames, "oc_new_1")
        .into_iter()
        .find(|card| {
            serde_json::to_string(card)
                .unwrap()
                .contains("欢迎使用新会话")
        })
        .expect("welcome card in new chat");
    let welcome_text = serde_json::to_string(&welcome).unwrap();
    assert!(welcome_text.contains("custom-chat"), "{welcome_text}");
    assert!(welcome_text.contains("myproj"), "{welcome_text}");
    assert!(welcome_text.contains("claude-sonnet-5"), "{welcome_text}");
    assert!(welcome_text.contains("high"), "{welcome_text}");
    let source_replies = session_text_frames(&frames, "oc_src");
    assert!(
        source_replies.iter().any(|text| {
            text.contains("已创建新会话")
                && text.contains("custom-chat")
                && text.contains("oc_new_1")
        }),
        "{source_replies:?}"
    );
    let created_card = last_session_updated_card(&transport, &opened.message_id);
    let created_text = serde_json::to_string(&created_card).unwrap();
    assert!(created_text.contains("会话已创建"), "{created_text}");
    assert!(created_text.contains("oc_new_1"), "{created_text}");
}

#[tokio::test]
async fn new_session_failure_writes_nothing_and_retry_cancel_work() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("repo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let project_dir_text = project_dir.to_string_lossy().to_string();
    let provisioner = SessionFakeProvisioner::default();
    let (bridge, transport) = session_bridge(dir.path(), provisioner.clone());
    let opened = bridge
        .open_new_session_wizard(session_context("oc_src", "om_src", "ou_alice"))
        .await
        .expect("opened");
    let frames = transport.frames();
    let step1 = frames
        .iter()
        .find_map(|frame| match frame {
            Frame::Card {
                message_id, card, ..
            } if message_id == &opened.message_id => Some(card.clone()),
            _ => None,
        })
        .expect("step1");
    let next = session_callback_eq(&step1, &format!("new_session:next:{}", opened.request_id));
    let next_event = new_session_card_action(
        next,
        Some(json!({ "group_name": "fail-chat", "project": project_dir_text })),
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    assert_eq!(
        bridge.handle_card_action(&next_event).await.as_deref(),
        Some("请选择模型与思考强度。")
    );
    let step2 = last_session_updated_card(&transport, &opened.message_id);
    let confirm = session_callback_eq(
        &step2,
        &format!("new_session:confirm:{}", opened.request_id),
    );
    let failure_message = "创建群聊失败：应用缺少飞书 im:chat 权限，请在开发者后台开通后重试。";
    provisioner.set_failure(Some(failure_message));
    let confirm_event = new_session_card_action(
        confirm,
        None,
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    let toast = bridge.handle_card_action(&confirm_event).await;
    assert!(
        toast
            .as_deref()
            .is_some_and(|text| text.contains("创建会话失败")),
        "{toast:?}"
    );
    assert_eq!(provisioner.calls().len(), 1);
    assert!(
        bridge
            .scope_settings_store()
            .get("oc_new_1")
            .await
            .is_none(),
        "failed creation must not write scope settings"
    );
    let paths = AppPaths::resolve(dir.path(), "test").expect("paths");
    let workspaces =
        larkline_persistence::WorkspaceStore::load(&paths.workspaces_file).expect("workspaces");
    assert_eq!(workspaces.cwd_for("oc_new_1"), None);
    assert!(
        bridge.projects_store().get("repo").await.is_none(),
        "failed creation must not write projects"
    );

    let error_card = last_session_updated_card(&transport, &opened.message_id);
    let error_text = serde_json::to_string(&error_card).unwrap();
    assert!(error_text.contains("创建会话失败"), "{error_text}");
    assert!(error_text.contains("im:chat"), "{error_text}");
    let frames = transport.frames();
    let replies = session_text_frames(&frames, "oc_src");
    assert!(
        replies
            .iter()
            .any(|text| text.contains("创建会话失败") && text.contains("im:chat")),
        "{replies:?}"
    );

    provisioner.set_failure(None);
    let retry = session_callback_contains(
        &error_card,
        &format!("new_session:retry:{}", opened.request_id),
    );
    let retry_event =
        new_session_card_action(retry, None, "oc_src", Some(&opened.message_id), "ou_alice");
    assert_eq!(
        bridge.handle_card_action(&retry_event).await.as_deref(),
        Some("会话已创建。")
    );
    assert_eq!(provisioner.calls().len(), 2);
    assert!(
        bridge
            .scope_settings_store()
            .get("oc_new_1")
            .await
            .is_some(),
        "successful retry writes settings"
    );

    // Cancel from a fresh wizard with no carrier message id falls back to a
    // new card message, and repeated/unknown wizard clicks are rejected.
    let opened2 = bridge
        .open_new_session_wizard(session_context("oc_src", "om_src_2", "ou_alice"))
        .await
        .expect("opened2");
    let frames = transport.frames();
    let step1b = frames
        .iter()
        .rev()
        .find_map(|frame| match frame {
            Frame::Card { chat_id, card, .. } if chat_id == "oc_src" => Some(card.clone()),
            _ => None,
        })
        .expect("step1b");
    let cancel = session_callback_eq(
        &step1b,
        &format!("new_session:cancel:{}", opened2.request_id),
    );
    let frames_before = transport.frames().len();
    let cancel_event = new_session_card_action(cancel.clone(), None, "oc_src", None, "ou_alice");
    assert_eq!(
        bridge.handle_card_action(&cancel_event).await.as_deref(),
        Some("已取消创建会话。")
    );
    let frames = transport.frames();
    let new_cards_after: Vec<Value> = frames[frames_before..]
        .iter()
        .filter_map(|frame| match frame {
            Frame::Card { card, .. } => Some(card.clone()),
            _ => None,
        })
        .collect();
    assert!(
        new_cards_after.iter().any(|card| {
            serde_json::to_string(card)
                .unwrap()
                .contains("已取消创建会话")
        }),
        "missing fallback cancelled card"
    );
    let cancel_again = new_session_card_action(cancel, None, "oc_src", None, "ou_alice");
    assert_eq!(
        bridge.handle_card_action(&cancel_again).await.as_deref(),
        Some("该向导已失效，请重新发送 /new 打开创建向导。")
    );
    assert_eq!(
        provisioner.calls().len(),
        2,
        "cancel must not create groups"
    );
}

#[tokio::test]
async fn new_session_callbacks_reject_bad_tokens_operators_and_foreign_chats() {
    let dir = tempfile::tempdir().unwrap();
    let provisioner = SessionFakeProvisioner::default();
    let (bridge, transport) = session_bridge(dir.path(), provisioner.clone());
    let opened = bridge
        .open_new_session_wizard(session_context("oc_src", "om_src", "ou_alice"))
        .await
        .expect("opened");
    let frames = transport.frames();
    let step1 = frames
        .iter()
        .find_map(|frame| match frame {
            Frame::Card {
                message_id, card, ..
            } if message_id == &opened.message_id => Some(card.clone()),
            _ => None,
        })
        .expect("step1");
    let cancel = session_callback_eq(&step1, &format!("new_session:cancel:{}", opened.request_id));

    let mut forged = cancel.clone();
    forged["token"] = json!("00".repeat(32));
    let forged_event =
        new_session_card_action(forged, None, "oc_src", Some(&opened.message_id), "ou_alice");
    assert_eq!(
        bridge.handle_card_action(&forged_event).await.as_deref(),
        Some("操作已失效，请重新发起。")
    );

    let mut tampered = cancel.clone();
    tampered["action"] = json!(format!("new_session:cancel:{}x", opened.request_id));
    let tampered_event = new_session_card_action(
        tampered,
        None,
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    assert_eq!(
        bridge.handle_card_action(&tampered_event).await.as_deref(),
        Some("操作已失效，请重新发起。")
    );

    let wrong_clicker = new_session_card_action(
        cancel.clone(),
        None,
        "oc_src",
        Some(&opened.message_id),
        "ou_mallory",
    );
    assert_eq!(
        bridge.handle_card_action(&wrong_clicker).await.as_deref(),
        Some("只有发起本次会话创建的用户可以操作。")
    );

    let foreign_chat = new_session_card_action(
        cancel.clone(),
        None,
        "oc_foreign",
        Some(&opened.message_id),
        "ou_alice",
    );
    assert_eq!(
        bridge.handle_card_action(&foreign_chat).await.as_deref(),
        Some("操作已失效，请重新发起。")
    );

    let mut missing_context = new_session_card_action(
        cancel.clone(),
        None,
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    missing_context.card_context = None;
    assert_eq!(
        bridge.handle_card_action(&missing_context).await.as_deref(),
        Some("操作已失效，请重新发起。")
    );

    // The legitimate initiator can still cancel after all rejected attempts.
    let valid =
        new_session_card_action(cancel, None, "oc_src", Some(&opened.message_id), "ou_alice");
    assert_eq!(
        bridge.handle_card_action(&valid).await.as_deref(),
        Some("已取消创建会话。")
    );
    assert!(provisioner.calls().is_empty());
}

#[tokio::test]
async fn new_session_direct_create_validates_and_rejects_invalid_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("repo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let project_text = project_dir.to_string_lossy().to_string();
    let canonical = project_dir
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let provisioner = SessionFakeProvisioner::default();
    let (bridge, transport) = session_bridge(dir.path(), provisioner.clone());
    let context = session_context("oc_dm", "om_dm", "ou_bob");

    let args = parse_new_session_args(&format!(
        "\"direct chat\" --project \"{project_text}\" --model claude-sonnet-5 --effort high"
    ))
    .expect("args");
    let request = NewSessionRequest::from_context(&context).with_args(args);
    let created = bridge.create_new_session(request).await.expect("created");
    assert_eq!(created.chat_id, "oc_new_1");
    assert_eq!(created.group_name, "direct chat");
    assert_eq!(created.agent, AgentKind::Claude);
    assert_eq!(created.model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(created.effort.as_deref(), Some("high"));
    assert_eq!(created.project_name.as_deref(), Some("repo"));
    assert_eq!(created.cwd.to_string_lossy(), canonical);

    let calls = provisioner.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "direct chat");
    assert_eq!(calls[0].1, vec!["ou_bob".to_string()]);

    let settings = bridge
        .scope_settings_store()
        .get("oc_new_1")
        .await
        .expect("settings");
    assert_eq!(settings.project_name.as_deref(), Some("repo"));
    assert_eq!(settings.cwd.as_deref(), Some(canonical.as_str()));
    assert_eq!(settings.created_by.as_deref(), Some("ou_bob"));
    let paths = AppPaths::resolve(dir.path(), "test").expect("paths");
    let workspaces =
        larkline_persistence::WorkspaceStore::load(&paths.workspaces_file).expect("workspaces");
    assert_eq!(workspaces.cwd_for("oc_new_1"), Some(canonical.as_str()));
    {
        let projects = bridge.projects_store();
        let saved = projects.get("repo").await.expect("auto-saved project");
        assert_eq!(saved.realpath, canonical);
        // New session group receives the welcome card; source gets reply.
        drop(projects);
        let frames = transport.frames();
        let welcome = session_sent_cards(&frames, "oc_new_1")
            .into_iter()
            .find(|card| {
                serde_json::to_string(card)
                    .unwrap()
                    .contains("欢迎使用新会话")
            })
            .expect("welcome card");
        assert!(
            serde_json::to_string(&welcome)
                .unwrap()
                .contains("direct chat")
        );
        let replies = session_text_frames(&frames, "oc_dm");
        assert!(
            replies.iter().any(|text| {
                text.contains("已创建新会话")
                    && text.contains("direct chat")
                    && text.contains("oc_new_1")
            }),
            "{replies:?}"
        );
    }

    // Invalid model / effort / project / agent are rejected before any
    // provisioning call or store write.
    for (extra, needle) in [
        ("--model no-such-model", "不支持模型"),
        ("--effort turbo", "思考强度"),
        ("--project /definitely/not/a/real/larkline/path", "项目路径"),
    ] {
        let args = parse_new_session_args(&format!("bad --project \"{project_text}\" {extra}"))
            .unwrap_or_else(|_| parse_new_session_args(&format!("bad {extra}")).expect("args"));
        let request = NewSessionRequest::from_context(&context).with_args(args);
        let error = bridge
            .create_new_session(request)
            .await
            .expect_err("invalid input must fail");
        assert!(error.contains(needle), "{extra}: {error}");
    }
    let mut args =
        parse_new_session_args(&format!("bad --project \"{project_text}\"")).expect("args");
    args.agent = Some(AgentKind::Codex);
    let error = bridge
        .create_new_session(NewSessionRequest::from_context(&context).with_args(args))
        .await
        .expect_err("disabled agent must fail");
    assert!(error.contains("Codex"), "{error}");
    assert_eq!(provisioner.calls().len(), 1);
    assert_eq!(bridge.scope_settings_store().entries().await.len(), 1);
    assert_eq!(bridge.projects_store().entries().await.len(), 1);
}

#[tokio::test]
async fn new_session_wizard_revalidates_agent_project_model_and_effort() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("repo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let project_text = project_dir.to_string_lossy().to_string();
    let provisioner = SessionFakeProvisioner::default();
    let profile = session_profile_with(vec![AgentKind::Claude, AgentKind::Codex]);
    let (bridge, transport) = session_bridge_with_profile(dir.path(), profile, provisioner.clone());
    bridge
        .agent_registry()
        .register(Arc::new(SessionUnavailableAdapter {
            kind: AgentKind::Codex,
        }));
    let caps = Arc::new(Mutex::new(static_capabilities(AgentKind::Claude)));
    bridge
        .agent_registry()
        .register(Arc::new(SessionMutableCapsAdapter {
            kind: AgentKind::Claude,
            caps: Arc::clone(&caps),
        }));

    // A unavailable agent button is rendered disabled and its signed click is
    // rejected server-side without mutating the selection.
    let opened = bridge
        .open_new_session_wizard(session_context("oc_src", "om_src", "ou_alice"))
        .await
        .expect("opened");
    let frames = transport.frames();
    let step1 = frames
        .iter()
        .find_map(|frame| match frame {
            Frame::Card {
                message_id, card, ..
            } if message_id == &opened.message_id => Some(card.clone()),
            _ => None,
        })
        .expect("step1");
    let codex_click = session_callback_eq(
        &step1,
        &format!("new_session:select_agent:{}:codex", opened.request_id),
    );
    let codex_event = new_session_card_action(
        codex_click,
        None,
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    let toast = bridge.handle_card_action(&codex_event).await;
    assert!(
        toast
            .as_deref()
            .is_some_and(|text| text.contains("Codex") && text.contains("不可用")),
        "{toast:?}"
    );

    // Reach step 2, pick a model, then make that model disappear from the
    // agent's capabilities; confirm must revalidate and fail without creating.
    let next = session_callback_eq(&step1, &format!("new_session:next:{}", opened.request_id));
    let next_event = new_session_card_action(
        next,
        Some(json!({ "project": project_text })),
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    assert_eq!(
        bridge.handle_card_action(&next_event).await.as_deref(),
        Some("请选择模型与思考强度。")
    );
    let step2 = last_session_updated_card(&transport, &opened.message_id);
    let model = session_callback_eq(
        &step2,
        &format!(
            "new_session:select_model:{}:claude-sonnet-5",
            opened.request_id
        ),
    );
    let model_event =
        new_session_card_action(model, None, "oc_src", Some(&opened.message_id), "ou_alice");
    assert_eq!(
        bridge.handle_card_action(&model_event).await.as_deref(),
        Some("已选择模型。")
    );
    {
        let mut current = caps.lock().unwrap();
        *current = AgentCapabilities {
            agent: AgentKind::Claude,
            available: true,
            unavailable_reason: None,
            models: vec![larkline_agent::AgentOption {
                id: None,
                label: "跟随默认".to_string(),
                is_default: true,
            }],
            efforts: static_efforts(AgentKind::Claude),
            ..static_capabilities(AgentKind::Claude)
        };
    }
    let step2 = last_session_updated_card(&transport, &opened.message_id);
    let confirm = session_callback_eq(
        &step2,
        &format!("new_session:confirm:{}", opened.request_id),
    );
    let confirm_event = new_session_card_action(
        confirm,
        None,
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    let toast = bridge.handle_card_action(&confirm_event).await;
    assert!(
        toast
            .as_deref()
            .is_some_and(|text| text.contains("创建会话失败") && text.contains("不支持模型")),
        "{toast:?}"
    );
    assert!(
        provisioner.calls().is_empty(),
        "revalidation failure must not call create_group"
    );
    assert!(bridge.scope_settings_store().entries().await.is_empty());
    let error_card = last_session_updated_card(&transport, &opened.message_id);
    assert!(
        serde_json::to_string(&error_card)
            .unwrap()
            .contains("创建会话失败")
    );
    let frames = transport.frames();
    assert!(
        session_text_frames(&frames, "oc_src")
            .iter()
            .any(|text| text.contains("创建会话失败") && text.contains("不支持模型"))
    );

    // Removing the project directory before confirm also fails revalidation.
    let opened2 = bridge
        .open_new_session_wizard(session_context("oc_src", "om_src_2", "ou_alice"))
        .await
        .expect("opened2");
    let frames = transport.frames();
    let step1b = frames
        .iter()
        .rev()
        .find_map(|frame| match frame {
            Frame::Card { chat_id, card, .. } if chat_id == "oc_src" => Some(card.clone()),
            _ => None,
        })
        .expect("step1b");
    let next_b = session_callback_eq(&step1b, &format!("new_session:next:{}", opened2.request_id));
    let next_b_event = new_session_card_action(
        next_b,
        Some(json!({ "project": project_text })),
        "oc_src",
        Some(&opened2.message_id),
        "ou_alice",
    );
    assert_eq!(
        bridge.handle_card_action(&next_b_event).await.as_deref(),
        Some("请选择模型与思考强度。")
    );
    std::fs::remove_dir_all(&project_dir).unwrap();
    let step2b = last_session_updated_card(&transport, &opened2.message_id);
    let confirm_b = session_callback_eq(
        &step2b,
        &format!("new_session:confirm:{}", opened2.request_id),
    );
    let confirm_b_event = new_session_card_action(
        confirm_b,
        None,
        "oc_src",
        Some(&opened2.message_id),
        "ou_alice",
    );
    let toast = bridge.handle_card_action(&confirm_b_event).await;
    assert!(
        toast
            .as_deref()
            .is_some_and(|text| text.contains("创建会话失败") && text.contains("项目路径")),
        "{toast:?}"
    );
    assert!(provisioner.calls().is_empty());
    assert!(bridge.scope_settings_store().entries().await.is_empty());
    // Removing the selected effort from capabilities before confirm rejects too.
    std::fs::create_dir_all(&project_dir).unwrap();
    let opened3 = bridge
        .open_new_session_wizard(session_context("oc_src", "om_src_3", "ou_alice"))
        .await
        .expect("opened3");
    let frames = transport.frames();
    let step1c = frames
        .iter()
        .rev()
        .find_map(|frame| match frame {
            Frame::Card { chat_id, card, .. } if chat_id == "oc_src" => Some(card.clone()),
            _ => None,
        })
        .expect("step1c");
    let next_c = session_callback_eq(&step1c, &format!("new_session:next:{}", opened3.request_id));
    let next_c_event = new_session_card_action(
        next_c,
        Some(json!({ "project": project_text })),
        "oc_src",
        Some(&opened3.message_id),
        "ou_alice",
    );
    assert_eq!(
        bridge.handle_card_action(&next_c_event).await.as_deref(),
        Some("请选择模型与思考强度。")
    );
    let step2c = last_session_updated_card(&transport, &opened3.message_id);
    let effort_c = session_callback_eq(
        &step2c,
        &format!("new_session:select_effort:{}:high", opened3.request_id),
    );
    let effort_c_event = new_session_card_action(
        effort_c,
        None,
        "oc_src",
        Some(&opened3.message_id),
        "ou_alice",
    );
    assert_eq!(
        bridge.handle_card_action(&effort_c_event).await.as_deref(),
        Some("已选择思考强度。")
    );
    {
        let mut current = caps.lock().unwrap();
        current.efforts = vec![larkline_agent::AgentOption {
            id: None,
            label: "跟随默认".to_string(),
            is_default: true,
        }];
    }
    let step2c = last_session_updated_card(&transport, &opened3.message_id);
    let confirm_c = session_callback_eq(
        &step2c,
        &format!("new_session:confirm:{}", opened3.request_id),
    );
    let confirm_c_event = new_session_card_action(
        confirm_c,
        None,
        "oc_src",
        Some(&opened3.message_id),
        "ou_alice",
    );
    let toast = bridge.handle_card_action(&confirm_c_event).await;
    assert!(
        toast
            .as_deref()
            .is_some_and(|text| text.contains("创建会话失败") && text.contains("思考强度")),
        "{toast:?}"
    );
    assert!(provisioner.calls().is_empty());
    assert!(bridge.scope_settings_store().entries().await.is_empty());
}

fn block_store_file_with_directory(path: &Path) {
    if path.exists() {
        if path.is_dir() {
            return;
        }
        std::fs::remove_file(path).expect("remove existing store file");
    }
    std::fs::create_dir_all(path).expect("create directory blocking store file");
}

#[tokio::test]
async fn new_session_persistence_failure_commits_group_and_never_retries() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("repo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let project_text = project_dir.to_string_lossy().to_string();
    let provisioner = SessionFakeProvisioner::default();
    let (bridge, transport) = session_bridge(dir.path(), provisioner.clone());
    let opened = bridge
        .open_new_session_wizard(session_context("oc_src", "om_src", "ou_alice"))
        .await
        .expect("opened");
    let frames = transport.frames();
    let step1 = frames
        .iter()
        .find_map(|frame| match frame {
            Frame::Card {
                message_id, card, ..
            } if message_id == &opened.message_id => Some(card.clone()),
            _ => None,
        })
        .expect("step1");
    let next = session_callback_eq(&step1, &format!("new_session:next:{}", opened.request_id));
    let next_event = new_session_card_action(
        next,
        Some(json!({
            "group_name": "persist-chat",
            "project": project_text,
            "project_name": "persistproj",
        })),
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    assert_eq!(
        bridge.handle_card_action(&next_event).await.as_deref(),
        Some("请选择模型与思考强度。")
    );
    let step2 = last_session_updated_card(&transport, &opened.message_id);
    let confirm = session_callback_eq(
        &step2,
        &format!("new_session:confirm:{}", opened.request_id),
    );
    let cancel = session_callback_eq(&step2, &format!("new_session:cancel:{}", opened.request_id));

    // Force WorkspaceStore's save to fail after ProjectStore and
    // ScopeSettingsStore writes have succeeded.
    let paths = AppPaths::resolve(dir.path(), "test").expect("paths");
    block_store_file_with_directory(&paths.workspaces_file);

    let confirm_event = new_session_card_action(
        confirm.clone(),
        None,
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    let toast = bridge
        .handle_card_action(&confirm_event)
        .await
        .expect("toast");
    assert!(toast.contains("persist-chat"), "{toast}");
    assert!(toast.contains("oc_new_1"), "{toast}");
    assert!(toast.contains("已创建"), "{toast}");
    assert!(toast.contains("保存会话设置失败"), "{toast}");
    assert!(toast.contains("未保存"), "{toast}");
    assert!(toast.contains("回滚"), "{toast}");
    assert!(!toast.contains("未写入任何会话设置"), "{toast}");
    assert_eq!(provisioner.calls().len(), 1, "create_group called once");

    // Terminal committed-error card: no retry/confirm/cancel callbacks and no
    // false "nothing written" claim.
    let terminal = last_session_updated_card(&transport, &opened.message_id);
    let terminal_text = serde_json::to_string(&terminal).unwrap();
    assert!(terminal_text.contains("群聊已创建"), "{terminal_text}");
    assert!(
        terminal_text.contains("保存会话设置失败") || terminal_text.contains("保存失败"),
        "{terminal_text}"
    );
    assert!(terminal_text.contains("oc_new_1"), "{terminal_text}");
    assert!(terminal_text.contains("不可重试创建"), "{terminal_text}");
    assert!(
        !terminal_text.contains("new_session:retry:"),
        "{terminal_text}"
    );
    assert!(
        !terminal_text.contains("new_session:confirm:"),
        "{terminal_text}"
    );
    assert!(!terminal_text.contains("__bridge_cb"), "{terminal_text}");
    assert!(
        !terminal_text.contains("未写入任何会话设置"),
        "{terminal_text}"
    );

    // Source gets a terminal warning, not a success reply, and the new group
    // does not receive a misleading welcome card.
    let frames = transport.frames();
    let replies = session_text_frames(&frames, "oc_src");
    assert!(
        replies
            .iter()
            .any(|text| text.contains("oc_new_1") && text.contains("保存会话设置失败")),
        "{replies:?}"
    );
    assert!(
        !replies.iter().any(|text| text.contains("已创建新会话")),
        "{replies:?}"
    );
    assert!(
        session_sent_cards(&frames, "oc_new_1").is_empty(),
        "persistence failure must not send success welcome card"
    );

    // Earlier successful store writes were rolled back, both in memory and on
    // disk (scope settings + project record).
    assert!(
        bridge
            .scope_settings_store()
            .get("oc_new_1")
            .await
            .is_none()
    );
    assert!(bridge.projects_store().get("persistproj").await.is_none());
    let loaded_scope = larkline_persistence::ScopeSettingsStore::load(&paths.scope_settings_file)
        .expect("load scope settings");
    assert!(loaded_scope.get("oc_new_1").is_none());
    let loaded_projects =
        larkline_persistence::ProjectStore::load(&paths.projects_file).expect("load projects");
    assert!(loaded_projects.get("persistproj").is_none());
    std::fs::remove_dir(&paths.workspaces_file).expect("unblock workspaces path");
    let loaded_workspaces = larkline_persistence::WorkspaceStore::load(&paths.workspaces_file)
        .expect("load workspaces");
    assert_eq!(loaded_workspaces.cwd_for("oc_new_1"), None);

    // Repeated confirm and a stale cancel cannot re-provision or unwind the
    // committed terminal state.
    let repeated = new_session_card_action(
        confirm,
        None,
        "oc_src",
        Some(&opened.message_id),
        "ou_alice",
    );
    let repeated_toast = bridge
        .handle_card_action(&repeated)
        .await
        .expect("repeated toast");
    assert!(repeated_toast.contains("请勿重复"), "{repeated_toast}");
    let cancel_event =
        new_session_card_action(cancel, None, "oc_src", Some(&opened.message_id), "ou_alice");
    let cancel_toast = bridge
        .handle_card_action(&cancel_event)
        .await
        .expect("cancel toast");
    assert!(cancel_toast.contains("请勿重复"), "{cancel_toast}");
    assert_eq!(provisioner.calls().len(), 1, "no duplicate group creation");
    assert!(
        bridge
            .scope_settings_store()
            .get("oc_new_1")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn new_session_direct_persistence_failure_reports_committed_group() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("repo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let project_text = project_dir.to_string_lossy().to_string();
    let provisioner = SessionFakeProvisioner::default();
    let (bridge, transport) = session_bridge(dir.path(), provisioner.clone());
    let paths = AppPaths::resolve(dir.path(), "test").expect("paths");
    block_store_file_with_directory(&paths.projects_file);

    let context = session_context("oc_dm", "om_dm", "ou_bob");
    let args = parse_new_session_args(&format!("\"direct-persist\" --project \"{project_text}\""))
        .expect("args");
    let error = bridge
        .create_new_session(NewSessionRequest::from_context(&context).with_args(args))
        .await
        .expect_err("persistence failure must return terminal error");
    assert!(error.contains("direct-persist"), "{error}");
    assert!(error.contains("oc_new_1"), "{error}");
    assert!(error.contains("已创建"), "{error}");
    assert!(error.contains("保存会话设置失败"), "{error}");
    assert!(error.contains("项目记录"), "{error}");
    assert!(error.contains("请勿重复创建"), "{error}");
    assert!(!error.contains("未写入任何会话设置"), "{error}");
    assert_eq!(provisioner.calls().len(), 1);
    assert!(bridge.scope_settings_store().entries().await.is_empty());
    assert!(bridge.projects_store().entries().await.is_empty());
    assert!(
        transport.frames().is_empty(),
        "direct persistence failure must not send a success reply or welcome card"
    );
}

fn admin_session_bridge(root: &Path) -> (Arc<Bridge>, FakeTransport) {
    let mut profile = session_profile_with(vec![AgentKind::Claude]);
    profile.access = Some(larkline_core::config::Access {
        admins: vec!["ou_user".to_string()],
        ..Default::default()
    });
    session_bridge_with_profile(root, profile, SessionFakeProvisioner::default())
}

async fn command_reply(
    bridge: &Arc<Bridge>,
    transport: &FakeTransport,
    id: &str,
    text: &str,
) -> String {
    let before = session_text_frames(&transport.frames(), "oc_cmd").len();
    bridge.handle_message(message(id, "oc_cmd", text)).await;
    let frames = transport.frames();
    let texts = session_text_frames(&frames, "oc_cmd");
    assert!(texts.len() > before, "no reply text for {text}");
    texts[before..].join("\n")
}

#[tokio::test]
async fn new_command_wizard_card_is_silent_and_new_chat_alias_hints_migration() {
    let dir = tempfile::tempdir().unwrap();
    let provisioner = SessionFakeProvisioner::default();
    let (bridge, transport) = session_bridge(dir.path(), provisioner.clone());

    bridge
        .handle_message(message("om_new", "oc_dm", "/new"))
        .await;
    let frames = transport.frames();
    assert_eq!(session_sent_cards(&frames, "oc_dm").len(), 1);
    assert!(
        session_text_frames(&frames, "oc_dm").is_empty(),
        "no-arg /new must not send a duplicate text reply: {frames:?}"
    );
    assert!(provisioner.calls().is_empty());

    bridge
        .handle_message(message("om_chat", "oc_dm", "/new chat"))
        .await;
    let frames = transport.frames();
    assert_eq!(session_sent_cards(&frames, "oc_dm").len(), 2);
    let texts = session_text_frames(&frames, "oc_dm");
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("迁移"), "{texts:?}");
    assert!(texts[0].contains("/new"), "{texts:?}");
    assert!(provisioner.calls().is_empty());
}

#[tokio::test]
async fn new_command_direct_create_replies_once_and_alias_adds_hint() {
    let dir = tempfile::tempdir().unwrap();
    let project_dir = dir.path().join("repo");
    std::fs::create_dir_all(&project_dir).unwrap();
    let project_text = project_dir.to_string_lossy().to_string();
    let provisioner = SessionFakeProvisioner::default();
    let (bridge, transport) = session_bridge(dir.path(), provisioner.clone());

    let text = format!("/new \"direct chat\" --project \"{project_text}\"");
    bridge
        .handle_message(message("om_new", "oc_dm", &text))
        .await;
    let frames = transport.frames();
    let texts = session_text_frames(&frames, "oc_dm");
    assert_eq!(
        texts.len(),
        1,
        "direct /new must send one source reply: {texts:?}"
    );
    assert!(texts[0].contains("已创建新会话"), "{texts:?}");
    assert!(texts[0].contains("direct chat"), "{texts:?}");
    assert_eq!(provisioner.calls().len(), 1);

    let alias_text = format!("/new chat \"alias chat\" --project \"{project_text}\"");
    bridge
        .handle_message(message("om_alias", "oc_alias", &alias_text))
        .await;
    let frames = transport.frames();
    let alias_texts = session_text_frames(&frames, "oc_alias");
    assert_eq!(alias_texts.len(), 2, "{alias_texts:?}");
    assert!(
        alias_texts
            .iter()
            .any(|reply| reply.contains("已创建新会话")),
        "{alias_texts:?}"
    );
    assert!(
        alias_texts.iter().any(|reply| reply.contains("迁移")),
        "{alias_texts:?}"
    );
    assert_eq!(provisioner.calls().len(), 2);

    let before = session_text_frames(&frames, "oc_bad").len();
    bridge
        .handle_message(message("om_bad", "oc_bad", "/new bad --nope"))
        .await;
    let frames = transport.frames();
    let bad = &session_text_frames(&frames, "oc_bad")[before..];
    assert_eq!(bad.len(), 1, "{bad:?}");
    assert!(bad[0].contains("未知参数"), "{bad:?}");
    assert_eq!(provisioner.calls().len(), 2);
}

#[tokio::test]
async fn command_flow_session_clear_cd_ws_and_resume_use_effective_settings() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("initial-work");
    let target = dir.path().join("cmd-project");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&target).unwrap();
    let work_canonical = work.canonicalize().unwrap().to_string_lossy().to_string();
    let target_canonical = target.canonicalize().unwrap().to_string_lossy().to_string();
    let (bridge, transport) = admin_session_bridge(dir.path());
    let initial = ScopeSettings {
        project_name: None,
        cwd: Some(work_canonical.clone()),
        agent_id: Some(AgentKind::Claude),
        model: Some("claude-sonnet-5".into()),
        effort: Some("high".into()),
        ..Default::default()
    };
    bridge
        .scope_settings_store()
        .set("oc_cmd", initial.clone())
        .await
        .unwrap();

    let cleared = command_reply(&bridge, &transport, "om_clear", "/clear").await;
    assert!(cleared.contains("清空上下文"), "{cleared}");
    assert!(cleared.contains("保留"), "{cleared}");
    assert_eq!(
        bridge.scope_settings_store().get("oc_cmd").await,
        Some(initial.clone()),
        "/clear must preserve scope settings"
    );

    let shown = command_reply(&bridge, &transport, "om_show", "/session show").await;
    assert!(shown.contains("model: claude-sonnet-5"), "{shown}");
    assert!(shown.contains("agent: Claude Code"), "{shown}");

    let model = command_reply(
        &bridge,
        &transport,
        "om_model",
        "/session model claude-opus-4-8",
    )
    .await;
    assert!(model.contains("claude-opus-4-8"), "{model}");
    assert_eq!(
        bridge
            .scope_settings_store()
            .get("oc_cmd")
            .await
            .unwrap()
            .model
            .as_deref(),
        Some("claude-opus-4-8")
    );

    let effort = command_reply(&bridge, &transport, "om_effort", "/session effort max").await;
    assert!(effort.contains("max"), "{effort}");
    assert_eq!(
        bridge
            .scope_settings_store()
            .get("oc_cmd")
            .await
            .unwrap()
            .effort
            .as_deref(),
        Some("max")
    );

    let cd_text = format!("/cd {}", target.display());
    let cd = command_reply(&bridge, &transport, "om_cd", &cd_text).await;
    assert!(cd.contains("已切换 cwd"), "{cd}");
    {
        let store = bridge.scope_settings_store();
        let stored = store.get("oc_cmd").await.expect("scope settings");
        assert_eq!(stored.cwd.as_deref(), Some(target_canonical.as_str()));
        assert_eq!(stored.project_name, None);
        assert_eq!(stored.model.as_deref(), Some("claude-opus-4-8"));
        assert_eq!(stored.effort.as_deref(), Some("max"));
    }
    let pwd = command_reply(&bridge, &transport, "om_pwd", "/pwd").await;
    assert_eq!(pwd, format!("当前 cwd：{target_canonical}"));

    let status = command_reply(&bridge, &transport, "om_status", "/status").await;
    assert!(
        status.contains(&format!("cwd: {target_canonical}")),
        "{status}"
    );
    assert!(status.contains("model: claude-opus-4-8"), "{status}");
    assert!(status.contains("effort: max"), "{status}");

    let save = command_reply(&bridge, &transport, "om_save", "/ws save main").await;
    assert!(save.contains("工作目录别名已保存"), "{save}");
    assert_eq!(
        bridge
            .projects_store()
            .get("main")
            .await
            .map(|e| e.realpath.clone()),
        Some(target_canonical.clone())
    );
    let use_alias = command_reply(&bridge, &transport, "om_use", "/ws use main").await;
    assert!(use_alias.contains("已切换到"), "{use_alias}");
    let pwd_after_use = command_reply(&bridge, &transport, "om_pwd2", "/pwd").await;
    assert_eq!(pwd_after_use, format!("当前 cwd：{target_canonical}"));
    let remove = command_reply(&bridge, &transport, "om_remove", "/ws remove main").await;
    assert!(remove.contains("已删除工作目录别名"), "{remove}");
    assert!(bridge.projects_store().get("main").await.is_none());

    let resumed = command_reply(&bridge, &transport, "om_resume", "/resume use sess-1").await;
    assert!(resumed.contains("已完成"), "{resumed}");
    let status = command_reply(&bridge, &transport, "om_status2", "/status").await;
    assert!(status.contains("session: 可恢复（sess-1…）"), "{status}");

    let help = command_reply(&bridge, &transport, "om_help", "/help").await;
    for expected in ["/clear", "/session", "/new chat", "/new"] {
        assert!(help.contains(expected), "{expected}: {help}");
    }
}

fn write_test_executable(path: &Path, body: &str) {
    std::fs::write(path, body).expect("write test executable");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod test executable");
}

fn slow_agent_body(marker: &Path, session_id: &str) -> String {
    format!(
        "#!/bin/sh\n\
         cat > /dev/null\n\
         echo started >> '{}'\n\
         printf '%s\\n' '{}'\n\
         printf '%s\\n' '{}'\n\
         sleep 1\n\
         printf '%s\\n' '{}'\n\
         printf '%s\\n' '{}'\n",
        marker.display(),
        claude_init(session_id),
        assistant_text("m1", "working on the live task"),
        assistant_text("m2", "finished live task"),
        json!({
            "type": "result",
            "session_id": session_id,
            "usage": { "input_tokens": 1, "output_tokens": 1 }
        })
    )
}

fn session_bridge_with_script(
    root: &Path,
    profile: ProfileConfig,
    provisioner: SessionFakeProvisioner,
    script: &str,
) -> (Arc<Bridge>, FakeTransport) {
    let paths = AppPaths::resolve(root, "test").expect("app paths");
    std::fs::create_dir_all(&paths.profile_dir).expect("profile dir");
    let agent = fake_agent(root, script);
    build_test_bridge(
        root,
        profile,
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        Arc::new(NoopReaction),
        Arc::new(provisioner),
        None,
        None,
        None,
    )
}

fn marker_lines(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

async fn wait_for_marker_lines(path: &Path, expected: usize, timeout: Duration) {
    // Like wait_for, keep the requested wait as a minimum rather than turning
    // CPU contention into a false failure.
    let deadline = tokio::time::Instant::now() + timeout.max(Duration::from_secs(10));
    loop {
        let lines = marker_lines(path);
        if lines >= expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {expected} agent start(s); got {lines}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn session_project_and_agent_flows_interrupt_clear_pending_and_context() {
    for kind in ["session_project", "session_agent"] {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base-workspace");
        let target = dir.path().join("target-workspace");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        let base_text = base.canonicalize().unwrap().to_string_lossy().to_string();
        let target_text = target.canonicalize().unwrap().to_string_lossy().to_string();
        let paths = AppPaths::resolve(dir.path(), "test").expect("paths");
        std::fs::create_dir_all(&paths.profile_dir).unwrap();
        let mut sessions = SessionStore::load(&paths.sessions_file).expect("sessions");
        sessions
            .set_agent("oc_cmd", AgentKind::Claude, "sess-old", &base_text)
            .unwrap();

        let marker = dir.path().join("agent-starts.log");
        let script = slow_agent_body(&marker, "sess-live");
        let codex_binary = dir.path().join("fake-codex");
        write_test_executable(&codex_binary, "#!/bin/sh\nexit 0\n");
        let mut profile = session_profile_with(vec![AgentKind::Claude, AgentKind::Codex]);
        profile.access = Some(larkline_core::config::Access {
            admins: vec!["ou_user".to_string()],
            ..Default::default()
        });
        if let Some(agents) = profile.agents.as_mut() {
            agents.binaries = Some(std::collections::BTreeMap::from([(
                AgentKind::Codex,
                codex_binary.to_string_lossy().to_string(),
            )]));
        }
        let (bridge, transport) = session_bridge_with_script(
            dir.path(),
            profile,
            SessionFakeProvisioner::default(),
            &script,
        );
        bridge
            .scope_settings_store()
            .set(
                "oc_cmd",
                ScopeSettings {
                    project_name: None,
                    cwd: Some(base_text.clone()),
                    agent_id: Some(AgentKind::Claude),
                    model: Some("claude-sonnet-5".into()),
                    effort: Some("high".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        bridge
            .handle_message(message("om_first", "oc_cmd", "first long task"))
            .await;
        wait_for_marker_lines(&marker, 1, Duration::from_secs(4)).await;
        bridge
            .handle_message(message("om_pending", "oc_cmd", "queued follow-up task"))
            .await;
        let command_text = match kind {
            "session_project" => format!("/session project {}", target.display()),
            _ => "/session agent codex".to_string(),
        };
        bridge
            .handle_message(message("om_boundary", "oc_cmd", &command_text))
            .await;

        let expected_reply = match kind {
            "session_project" => "会话项目已切换",
            _ => "会话 agent 已切换为 Codex",
        };
        wait_for(&transport, Duration::from_secs(4), |frames| {
            text_frames(frames)
                .iter()
                .any(|text| text.contains(expected_reply))
        })
        .await;
        wait_for(&transport, Duration::from_secs(4), |frames| {
            stream_cards(frames)
                .iter()
                .any(|card| card_json(card).contains("已被中断"))
        })
        .await;

        // The queued follow-up was discarded by the boundary command and must
        // never start a second agent run.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            marker_lines(&marker),
            1,
            "{kind} must clear the pending queue"
        );

        // The old session context was cleared and the new setting persisted.
        let reloaded = SessionStore::load(&paths.sessions_file).expect("reload sessions");
        assert_eq!(
            reloaded
                .raw("oc_cmd")
                .and_then(|entry| entry.session_id.clone()),
            None,
            "{kind} must clear the saved session context"
        );
        let stored = bridge
            .scope_settings_store()
            .get("oc_cmd")
            .await
            .expect("scope settings");
        match kind {
            "session_project" => {
                assert_eq!(stored.cwd.as_deref(), Some(target_text.as_str()));
                assert_eq!(stored.agent_id, Some(AgentKind::Claude));
                assert_eq!(stored.model.as_deref(), Some("claude-sonnet-5"));
                assert_eq!(stored.effort.as_deref(), Some("high"));
            }
            _ => {
                assert_eq!(stored.agent_id, Some(AgentKind::Codex));
                assert_eq!(stored.cwd.as_deref(), Some(base_text.as_str()));
                assert_eq!(stored.model, None);
                assert_eq!(stored.effort.as_deref(), Some("high"));
            }
        }
    }
}

#[tokio::test]
async fn session_show_model_and_effort_flows_keep_pending_and_do_not_interrupt() {
    for command_text in [
        "/session model claude-opus-4-8",
        "/session effort max",
        "/session show",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base-workspace");
        std::fs::create_dir_all(&base).unwrap();
        let base_text = base.canonicalize().unwrap().to_string_lossy().to_string();
        let marker = dir.path().join("agent-starts.log");
        let script = slow_agent_body(&marker, "sess-live");
        let mut profile = session_profile_with(vec![AgentKind::Claude]);
        profile.access = Some(larkline_core::config::Access {
            admins: vec!["ou_user".to_string()],
            ..Default::default()
        });
        let (bridge, transport) = session_bridge_with_script(
            dir.path(),
            profile,
            SessionFakeProvisioner::default(),
            &script,
        );
        let initial = ScopeSettings {
            project_name: None,
            cwd: Some(base_text.clone()),
            agent_id: Some(AgentKind::Claude),
            model: Some("claude-sonnet-5".into()),
            effort: Some("high".into()),
            ..Default::default()
        };
        bridge
            .scope_settings_store()
            .set("oc_cmd", initial.clone())
            .await
            .unwrap();

        bridge
            .handle_message(message("om_first", "oc_cmd", "first long task"))
            .await;
        wait_for_marker_lines(&marker, 1, Duration::from_secs(4)).await;
        bridge
            .handle_message(message("om_pending", "oc_cmd", "queued follow-up task"))
            .await;
        bridge
            .handle_message(message("om_session", "oc_cmd", command_text))
            .await;

        let expected_reply = match command_text {
            "/session model claude-opus-4-8" => "claude-opus-4-8",
            "/session effort max" => "max",
            _ => "当前会话设置",
        };
        wait_for(&transport, Duration::from_secs(4), |frames| {
            text_frames(frames)
                .iter()
                .any(|text| text.contains(expected_reply))
        })
        .await;

        // Pending queue survives: after the first run finishes normally, the
        // queued follow-up starts a second agent invocation.
        wait_for_marker_lines(&marker, 2, Duration::from_secs(5)).await;
        wait_for(&transport, Duration::from_secs(4), |frames| {
            stream_cards(frames)
                .iter()
                .filter(|card| card_json(card).contains("finished live task"))
                .count()
                >= 2
        })
        .await;
        let frames = transport.frames();
        assert!(
            stream_cards(&frames)
                .iter()
                .all(|card| !card_json(card).contains("已被中断")),
            "{command_text} must not interrupt the live run: {frames:#?}"
        );
        let texts = text_frames(&frames);
        if command_text != "/session show" {
            assert!(
                texts.iter().any(|text| text.contains("未中断当前任务")),
                "{command_text} reply missing: {texts:?}"
            );
        }
        let stored = bridge
            .scope_settings_store()
            .get("oc_cmd")
            .await
            .expect("scope settings");
        match command_text {
            "/session model claude-opus-4-8" => {
                assert_eq!(stored.model.as_deref(), Some("claude-opus-4-8"));
                assert_eq!(stored.effort.as_deref(), Some("high"));
            }
            "/session effort max" => {
                assert_eq!(stored.model.as_deref(), Some("claude-sonnet-5"));
                assert_eq!(stored.effort.as_deref(), Some("max"));
            }
            _ => {
                assert_eq!(stored.model.as_deref(), Some("claude-sonnet-5"));
                assert_eq!(stored.effort.as_deref(), Some("high"));
            }
        }
    }
}

/// ACP permission cards click through the bridge's internal action router
/// (not agent callback forwarding), enforce initiator/admin/chat/token rules,
/// and resolve the original server-side option id exactly once.
#[tokio::test]
async fn acp_permission_card_callback_router_allows_operator_or_admin_and_rejects_others() {
    let dir = tempfile::tempdir().unwrap();
    let mut profile = card_profile();
    profile.access = Some(larkline_core::config::Access {
        admins: vec!["ou_admin".into()],
        ..Default::default()
    });
    let agent = fake_agent(
        dir.path(),
        "#!/bin/sh\ncat > /dev/null\nprintf '%s\\n' '{\"type\":\"result\",\"session_id\":\"sess-unused\"}'\n",
    );
    let (bridge, fake) = test_bridge(
        dir.path(),
        profile,
        agent,
        Arc::new(FailingDownloader {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
        None,
    );
    let scenario = "oc_chat";
    let operator = "ou_user";
    let run_id = 77;
    let request_id = "req-runflow";
    let ctx = AcpRunContext {
        scope: scenario.to_string(),
        chat_id: scenario.to_string(),
        source_message_id: Some("om_source".to_string()),
        run_id,
        operator: operator.to_string(),
        agent_name: "OpenCode".to_string(),
        cwd: dir.path().join("workspace"),
        reply_in_thread: false,
        access: larkline_core::AccessMode::Workspace,
    };
    let request = PermissionRequest {
        request_id: request_id.to_string(),
        session_id: "ses_1".to_string(),
        tool_call: ToolCallUpdate {
            tool_call_id: "call_1".to_string(),
            fields: ToolCallFields {
                title: Some("Run command".to_string()),
                name: None,
                kind: Some(larkline_kernel::domain::acp::ToolKind::Execute),
                raw_input: Some(json!({ "command": "echo hi" })),
                locations: Some(vec![ToolCallLocation {
                    path: PathBuf::from("/work/repo"),
                }]),
                content: None,
            },
        },
        options: vec![
            PermissionOption {
                option_id: "opt_allow".to_string(),
                name: "Allow once".to_string(),
                kind: larkline_core::domain::permission::PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "opt_deny".to_string(),
                name: "Reject once".to_string(),
                kind: larkline_core::domain::permission::PermissionOptionKind::RejectOnce,
            },
        ],
    };
    let broker = bridge.acp_interactions();
    let task = {
        let broker = Arc::clone(&broker);
        let ctx = ctx.clone();
        tokio::spawn(async move { broker.handle_permission_request(&ctx, request).await })
    };

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let (message_id, card) = loop {
        let card = fake.frames().into_iter().find_map(|frame| match frame {
            Frame::Card {
                chat_id,
                message_id,
                card,
            } => {
                assert_eq!(chat_id, scenario);
                Some((message_id, card))
            }
            _ => None,
        });
        if let Some(card) = card {
            break card;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "permission card not sent"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let buttons: Vec<Value> = card["body"]["elements"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|element| element["tag"] == "button")
        .map(|element| element["behaviors"][0]["value"].clone())
        .collect();
    assert_eq!(buttons.len(), 2);
    let allow = buttons[0].clone();
    assert_eq!(allow["__bridge_cb"], true);
    assert_eq!(allow["option_index"], 0);
    assert!(allow.get("optionId").is_none());

    // Unauthorized member: denied with no resolution/card update.
    let denied = bridge
        .handle_card_action(&card_click(
            allow.clone(),
            &message_id,
            scenario,
            "ou_stranger",
        ))
        .await;
    assert!(
        denied.as_deref().unwrap().contains("只有发起"),
        "{denied:?}"
    );
    assert!(!task.is_finished());

    // Forwarded card click from another chat is rejected.
    let foreign = bridge
        .handle_card_action(&card_click(
            allow.clone(),
            &message_id,
            "oc_other",
            operator,
        ))
        .await;
    assert!(
        foreign.as_deref().unwrap().contains("操作已失效"),
        "{foreign:?}"
    );

    // A value carrying an agent bridge_token stays on the agent callback
    // branch and is never interpreted as an internal ACP action.
    let mut guarded = allow.clone();
    guarded["bridge_token"] = json!("bogus-agent-token");
    let guarded_status = bridge
        .handle_card_action(&card_click(guarded, &message_id, scenario, operator))
        .await;
    assert!(guarded_status.is_none(), "{guarded_status:?}");
    assert!(!task.is_finished());

    // Configured admin may resolve the run initiator's card.
    let handled = bridge
        .handle_card_action(&card_click(
            allow.clone(),
            &message_id,
            scenario,
            "ou_admin",
        ))
        .await;
    assert_eq!(handled.as_deref(), Some("已处理。"));
    let outcome = task.await.expect("permission handler task");
    match outcome {
        PermissionOutcome::Selected { option_id } => {
            assert_eq!(option_id.as_str(), "opt_allow");
        }
        other => panic!("expected selected outcome, got {other:?}"),
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let update = loop {
        let update = fake.frames().into_iter().find_map(|frame| match frame {
            Frame::UpdateCard { message_id, card } => Some((message_id, card)),
            _ => None,
        });
        if let Some(update) = update {
            break update;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "result card not updated"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert_eq!(update.0, message_id);
    let update_text = update.1.to_string();
    assert!(update_text.contains("ou_admin"), "{update_text}");
    assert!(!update_text.contains("__bridge_cb"), "{update_text}");

    // Duplicate click is handled without a second response or card update.
    let duplicate = bridge
        .handle_card_action(&card_click(allow, &message_id, scenario, operator))
        .await;
    assert_eq!(duplicate.as_deref(), Some("该授权请求已处理。"));
    let update_count = fake
        .frames()
        .into_iter()
        .filter(|frame| matches!(frame, Frame::UpdateCard { .. }))
        .count();
    assert_eq!(update_count, 1);
}
