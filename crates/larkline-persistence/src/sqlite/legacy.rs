//! Dry-run and transactional import of legacy file-backed state into SQLite.
//!
//! The helper only reads legacy files (`config.json`, `workspaces.json`,
//! `sessions.json`); it never rewrites or deletes them. Rollback therefore
//! means pointing Larkline back at the file-backed stores or discarding the
//! new SQLite file — no restore step is required.
//!
//! Imported records:
//!
//! * profile row with secret-scrubbed `config_json` (SecretRef references are
//!   preserved; literal secret values are removed);
//! * named workspaces, the profile default workspace and per-session cwds;
//! * conversations/sessions/agent_sessions derived from legacy scope entries.
//!
//! `import_legacy_state(..., dry_run = true)` computes and validates the plan
//! without touching the database.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use larkline_contract::model::settings::profile_default_workspace;
use larkline_kernel::config::{ProfileConfig, ProviderId};
use larkline_kernel::domain::ids::{
    AgentSessionRecordId, ConversationScopeId, ProfileId, SessionId, WorkspaceId,
};
use larkline_kernel::domain::{
    AgentSession, AgentSessionStatus, Conversation, Resumability, Session, SessionStatus, Workspace,
};

use crate::error::{CoreError, Result};
use crate::paths::AppPaths;
use crate::session::SessionStore;
use crate::store;
use crate::workspace::WorkspaceStore;

use super::SqliteStore;
use super::codec;
use super::repositories;

/// Planned SQLite rows derived from legacy files. Nothing is written while
/// building the plan.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LegacyImportPlan {
    pub profile_id: String,
    pub profile_name: String,
    /// Sanitized profile config (no literal secrets).
    pub profile_config: Option<Value>,
    pub workspaces: Vec<Workspace>,
    pub conversations: Vec<Conversation>,
    pub sessions: Vec<Session>,
    pub agent_sessions: Vec<AgentSession>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyImportValidation {
    pub issues: Vec<String>,
}

impl LegacyImportValidation {
    pub fn is_ok(&self) -> bool {
        self.issues.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyImportReport {
    pub dry_run: bool,
    pub profile_id: String,
    pub profiles_planned: usize,
    pub profiles_imported: usize,
    pub workspaces_planned: usize,
    pub workspaces_imported: usize,
    pub conversations_planned: usize,
    pub conversations_imported: usize,
    pub sessions_planned: usize,
    pub sessions_imported: usize,
    pub agent_sessions_planned: usize,
    pub agent_sessions_imported: usize,
    pub warnings: Vec<String>,
    pub validation: LegacyImportValidation,
}

/// Build the migration plan from legacy files without writing anything.
pub fn plan_legacy_import(
    root_dir: impl AsRef<Path>,
    profile: &str,
    fallback_default_agent: ProviderId,
) -> Result<LegacyImportPlan> {
    let paths = AppPaths::resolve(root_dir.as_ref().to_path_buf(), profile)?;
    let profile = paths.profile.clone();
    let now = Utc::now();
    let mut plan = LegacyImportPlan {
        profile_id: profile.clone(),
        profile_name: profile.clone(),
        ..LegacyImportPlan::default()
    };

    let root_config = store::load_root(&paths.config_file)?;
    let profile_config: Option<ProfileConfig> = root_config
        .as_ref()
        .and_then(|root| root.profile(&profile))
        .cloned();
    if root_config.is_some() && profile_config.is_none() {
        plan.warnings.push(format!(
            "profile `{profile}` not found in legacy config.json; importing workspaces/sessions with defaults"
        ));
    }
    let default_agent = profile_config
        .as_ref()
        .map(ProfileConfig::default_agent)
        .unwrap_or(fallback_default_agent);

    if let Some(config) = &profile_config {
        let mut value = serde_json::to_value(config)
            .map_err(|err| CoreError::Message(format!("serialize legacy profile: {err}")))?;
        codec::scrub_secrets(&mut value);
        plan.profile_config = Some(value);
    }

    let profile_id = ProfileId::new(profile.clone());

    // Workspaces: named aliases first (stable and human readable), then cwds.
    let mut used_names: HashSet<String> = HashSet::new();
    let mut path_to_workspace: HashMap<String, WorkspaceId> = HashMap::new();

    let workspaces = WorkspaceStore::load(paths.workspaces_file.clone())?;
    for (name, path) in workspaces.list_named() {
        let Some(canonical) = canonical_workspace_path(Path::new(&path)) else {
            plan.warnings.push(format!(
                "named workspace `{name}` skipped: path `{path}` is not an existing canonical directory"
            ));
            continue;
        };
        let workspace = Workspace {
            id: WorkspaceId::new(format!("workspace:{profile}:named:{name}")),
            profile_id: profile_id.clone(),
            name: unique_name(&mut used_names, &name),
            canonical_path: canonical.clone(),
            created_at: now,
            updated_at: now,
        };
        path_to_workspace
            .entry(canonical.to_string_lossy().to_string())
            .or_insert_with(|| workspace.id.clone());
        plan.workspaces.push(workspace);
    }

    if let Some(config) = &profile_config
        && let Some(default_dir) = profile_default_workspace(config)
    {
        match canonical_workspace_path(&default_dir) {
            Some(canonical) => {
                let key = canonical.to_string_lossy().to_string();
                if let std::collections::hash_map::Entry::Vacant(e) = path_to_workspace.entry(key) {
                    let workspace = Workspace {
                        id: WorkspaceId::new(format!("workspace:{profile}:default")),
                        profile_id: profile_id.clone(),
                        name: unique_name(&mut used_names, "default"),
                        canonical_path: canonical,
                        created_at: now,
                        updated_at: now,
                    };
                    e.insert(workspace.id.clone());
                    plan.workspaces.push(workspace);
                }
            }
            None => plan.warnings.push(format!(
                "default workspace `{}` skipped: path is not an existing canonical directory",
                default_dir.display()
            )),
        }
    }

    // Sessions/conversations/agent_sessions from legacy scope entries.
    let sessions = SessionStore::load(paths.sessions_file.clone())?;
    let default_cwd: Option<PathBuf> = profile_config.as_ref().and_then(profile_default_workspace);

    for (scope, entry) in sessions.entries() {
        let cwd = entry
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| default_cwd.clone());
        let Some(cwd) = cwd else {
            plan.warnings.push(format!(
                "scope `{scope}` skipped: no cwd and no profile default workspace"
            ));
            continue;
        };

        let Some(canonical) = canonical_workspace_path(&cwd) else {
            plan.warnings.push(format!(
                "scope `{scope}` skipped: cwd `{}` is not an existing canonical directory",
                cwd.display()
            ));
            continue;
        };
        let path_key = canonical.to_string_lossy().to_string();
        let workspace_id = if let Some(id) = path_to_workspace.get(&path_key) {
            id.clone()
        } else {
            let raw = canonical.to_string_lossy().to_string();
            let workspace = Workspace {
                id: WorkspaceId::new(format!("workspace:{profile}:cwd:{raw}")),
                profile_id: profile_id.clone(),
                name: unique_name(&mut used_names, &format!("cwd:{raw}")),
                canonical_path: canonical,
                created_at: now,
                updated_at: now,
            };
            path_to_workspace.insert(path_key, workspace.id.clone());
            plan.workspaces.push(workspace.clone());
            workspace.id
        };

        let (chat_id, thread_id) = split_scope(scope);
        let conversation_id = ConversationScopeId::new(format!("conversation:{profile}:{scope}"));
        plan.conversations.push(Conversation {
            id: conversation_id.clone(),
            profile_id: profile_id.clone(),
            chat_id,
            thread_id,
            owner_user_id: None,
            created_at: now,
            updated_at: now,
        });

        let agent = entry.agent_id.unwrap_or(default_agent);
        let provider_id = agent;
        let updated_at = timestamp_from_ms(entry.updated_at, now);
        let session_id = SessionId::new(format!("legacy-session:{profile}:{scope}"));
        plan.sessions.push(Session {
            id: session_id.clone(),
            conversation_id,
            workspace_id,
            active_provider: provider_id,
            status: SessionStatus::Idle,
            created_at: updated_at,
            updated_at,
        });

        let mut metadata = json!({
            "legacy_scope": scope,
            "legacy_agent": agent.provider_id(),
            "legacy_session_id": entry.session_id,
            "legacy_cwd": cwd.to_string_lossy(),
        });
        if let Some(minutes) = entry.idle_timeout_minutes {
            metadata["legacy_idle_timeout_minutes"] = json!(minutes);
        }
        let resumability = if entry.session_id.is_some() {
            Resumability::Resumable
        } else {
            Resumability::Unknown
        };
        plan.agent_sessions.push(AgentSession {
            id: AgentSessionRecordId::new(format!("legacy-agent-session:{profile}:{scope}")),
            session_id,
            provider_id,
            transport: agent.default_transport(),
            native_session_id: entry.session_id.clone(),
            runtime_id: None,
            cwd_at_creation: cwd,
            resumability,
            status: AgentSessionStatus::Idle,
            metadata,
        });
    }

    Ok(plan)
}

/// Validate identifiers, uniqueness constraints and secret scrubbing of a plan.
pub fn validate_legacy_import(plan: &LegacyImportPlan) -> LegacyImportValidation {
    let mut issues = Vec::new();
    if plan.profile_id.trim().is_empty() {
        issues.push("profile_id must not be empty".to_string());
    }
    if let Some(config) = &plan.profile_config
        && contains_secret_field(config)
    {
        issues.push("profile_config still contains a secret field".to_string());
    }

    let mut workspace_ids = HashSet::new();
    let mut workspace_names = HashSet::new();
    for workspace in &plan.workspaces {
        if workspace.id.as_str().trim().is_empty() {
            issues.push("workspace id must not be empty".to_string());
        }
        if workspace.name.trim().is_empty() {
            issues.push(format!("workspace `{}` has empty name", workspace.id));
        }
        if !is_canonical_workspace_path(&workspace.canonical_path) {
            issues.push(format!(
                "workspace `{}` has non-canonical or unresolved path `{}`",
                workspace.id,
                workspace.canonical_path.display()
            ));
        }
        if !workspace_ids.insert(workspace.id.clone()) {
            issues.push(format!("duplicate workspace id `{}`", workspace.id));
        }
        if !workspace_names.insert(workspace.name.clone()) {
            issues.push(format!(
                "duplicate workspace name `{}` for profile `{}`",
                workspace.name, workspace.profile_id
            ));
        }
    }

    let mut conversation_ids = HashSet::new();
    let mut conversation_scopes = HashSet::new();
    for conversation in &plan.conversations {
        if !conversation_ids.insert(conversation.id.clone()) {
            issues.push(format!("duplicate conversation id `{}`", conversation.id));
        }
        let scope_key = (
            conversation.profile_id.clone(),
            conversation.chat_id.clone(),
            conversation.thread_id.clone(),
        );
        if !conversation_scopes.insert(scope_key) {
            issues.push(format!(
                "duplicate conversation scope `{}` / `{}`",
                conversation.chat_id,
                conversation.thread_id.as_deref().unwrap_or("")
            ));
        }
    }

    let mut session_ids = HashSet::new();
    for session in &plan.sessions {
        if !session_ids.insert(session.id.clone()) {
            issues.push(format!("duplicate session id `{}`", session.id));
        }
    }

    let mut agent_session_ids = HashSet::new();
    for agent_session in &plan.agent_sessions {
        if !agent_session_ids.insert(agent_session.id.clone()) {
            issues.push(format!("duplicate agent_session id `{}`", agent_session.id));
        }
    }

    LegacyImportValidation { issues }
}

/// Plan, validate and optionally apply the legacy import in one transaction.
///
/// When `dry_run` is true the database is not touched; the report contains
/// planned counts, warnings and validation issues.
pub fn import_legacy_state(
    store: &SqliteStore,
    root_dir: impl AsRef<Path>,
    profile: &str,
    dry_run: bool,
    fallback_default_agent: ProviderId,
) -> Result<LegacyImportReport> {
    let plan = plan_legacy_import(root_dir.as_ref(), profile, fallback_default_agent)?;
    let validation = validate_legacy_import(&plan);
    let mut report = LegacyImportReport {
        dry_run,
        profile_id: plan.profile_id.clone(),
        profiles_planned: usize::from(plan.profile_config.is_some()),
        workspaces_planned: plan.workspaces.len(),
        conversations_planned: plan.conversations.len(),
        sessions_planned: plan.sessions.len(),
        agent_sessions_planned: plan.agent_sessions.len(),
        warnings: plan.warnings.clone(),
        validation: validation.clone(),
        ..LegacyImportReport::default()
    };
    report.warnings.extend(
        validation
            .issues
            .iter()
            .map(|issue| format!("validation: {issue}")),
    );

    if dry_run {
        return Ok(report);
    }
    if !validation.is_ok() {
        return Err(CoreError::Message(format!(
            "legacy import validation failed: {}",
            validation.issues.join("; ")
        )));
    }

    let conn = store.lock_conn();
    let tx = conn
        .unchecked_transaction()
        .map_err(|err| CoreError::Message(format!("sqlite import tx: {err}")))?;

    if let Some(config) = &plan.profile_config {
        repositories::upsert_profile(&tx, &plan.profile_id, &plan.profile_name, config)
            .map_err(import_err)?;
    }
    for workspace in &plan.workspaces {
        repositories::upsert_workspace(&tx, workspace).map_err(import_err)?;
    }
    for conversation in &plan.conversations {
        repositories::upsert_conversation(&tx, conversation).map_err(import_err)?;
    }
    for session in &plan.sessions {
        repositories::upsert_session(&tx, session).map_err(import_err)?;
    }
    for agent_session in &plan.agent_sessions {
        repositories::upsert_agent_session(&tx, agent_session).map_err(import_err)?;
    }
    tx.commit()
        .map_err(|err| CoreError::Message(format!("sqlite import commit: {err}")))?;

    report.profiles_imported = report.profiles_planned;
    report.workspaces_imported = report.workspaces_planned;
    report.conversations_imported = report.conversations_planned;
    report.sessions_imported = report.sessions_planned;
    report.agent_sessions_imported = report.agent_sessions_planned;
    Ok(report)
}

fn import_err(error: larkline_contract::ports::repositories::RepositoryError) -> CoreError {
    CoreError::Message(format!("sqlite legacy import: {error}"))
}

/// Resolve a legacy workspace/cwd path to an existing canonical directory.
/// Unresolvable paths, non-directories and symlink paths are never persisted
/// raw: callers skip them with a warning instead.
fn canonical_workspace_path(raw: &Path) -> Option<PathBuf> {
    if raw.as_os_str().is_empty() {
        return None;
    }
    let canonical = std::fs::canonicalize(raw).ok()?;
    if canonical.is_absolute() && canonical.is_dir() {
        Some(canonical)
    } else {
        None
    }
}

fn is_canonical_workspace_path(path: &Path) -> bool {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return false;
    }
    match std::fs::canonicalize(path) {
        Ok(resolved) => resolved == path && resolved.is_dir(),
        Err(_) => false,
    }
}

fn split_scope(scope: &str) -> (String, Option<String>) {
    match scope.split_once(':') {
        Some((chat, thread)) if !chat.is_empty() && !thread.is_empty() => {
            (chat.to_string(), Some(thread.to_string()))
        }
        _ => (scope.to_string(), None),
    }
}

fn timestamp_from_ms(ms: u64, fallback: DateTime<Utc>) -> DateTime<Utc> {
    let millis = i64::try_from(ms).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp_millis(millis).unwrap_or(fallback)
}

fn unique_name(used: &mut HashSet<String>, base: &str) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    let mut index = 2u32;
    loop {
        let candidate = format!("{base}-{index}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        index += 1;
    }
}

fn contains_secret_field(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, entry)| {
            if key.eq_ignore_ascii_case("secrets") {
                return true;
            }
            if codec::is_sensitive_key(key) {
                return match codec::sanitize_secret_ref(entry) {
                    Some(reference) => reference != *entry,
                    None => true,
                };
            }
            contains_secret_field(entry)
        }),
        Value::Array(items) => items.iter().any(contains_secret_field),
        Value::String(text) => codec::redact_sensitive_text(text) != *text,
        _ => false,
    }
}
