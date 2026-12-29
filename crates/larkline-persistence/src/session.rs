//! Resumable agent sessions, keyed by chat.
//!
//! Format-compatible with `src/session/store.ts`:
//!
//! ```json
//! { "oc_xxx": { "sessionId": "...", "cwd": "/work", "agentId": "claude", "updatedAt": 1700000000000 } }
//! ```
//!
//! A session is only resumable from the cwd and agent it was created with —
//! resuming from a different working directory or through a different agent
//! would point the agent at a session file it cannot find or misinterpret.
//! Legacy entries without `agentId` are filled in during migration with the
//! profile's default agent.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub use larkline_contract::model::scope_session::SessionEntry;

use crate::atomic::write_atomic;
use crate::error::{CoreError, Result};
use larkline_kernel::config::ProviderId;

#[derive(Debug, Clone, Default)]
pub struct SessionStore {
    path: PathBuf,
    data: BTreeMap<String, SessionEntry>,
}

impl SessionStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            data: BTreeMap::new(),
        }
    }

    pub fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let mut store = Self::new(path.clone());
        match fs::read(&path) {
            Ok(bytes) => {
                if bytes.iter().all(|b| b.is_ascii_whitespace()) {
                    return Ok(store);
                }
                let raw: BTreeMap<String, SessionEntry> =
                    serde_json::from_slice(&bytes).map_err(|e| CoreError::json(&path, e))?;
                for (chat_id, entry) in raw {
                    // Keep entries that are resumable or carry a preference /
                    // agent binding; discard empty shells.
                    if entry.has_state() {
                        store.data.insert(chat_id, entry);
                    }
                }
                Ok(store)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(store),
            Err(err) => Err(CoreError::io(&path, err)),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// All stored entries, ordered by scope.
    pub fn entries(&self) -> &BTreeMap<String, SessionEntry> {
        &self.data
    }

    /// Legacy compatibility lookup: session id for `chat_id` in `cwd`,
    /// ignoring `agent_id`.
    ///
    /// Kept for callers that have not been migrated to
    /// [`Self::resume_for_agent`] and for legacy tests. New production code
    /// must use [`Self::resume_for_agent`] so a session is never resumed
    /// through the wrong agent.
    pub fn resume_for(&self, chat_id: &str, cwd: &str) -> Option<&str> {
        self.data
            .get(chat_id)
            .filter(|entry| entry.cwd.as_deref() == Some(cwd))
            .and_then(|entry| entry.session_id.as_deref())
    }

    /// Session id for `chat_id` only when both `agent` and `cwd` match.
    ///
    /// Entries whose `agent_id` is `None` (legacy data) do not match until
    /// [`Self::fill_legacy_agent`] / [`Self::migrate_legacy_agent`] has run.
    pub fn resume_for_agent(&self, chat_id: &str, agent: ProviderId, cwd: &str) -> Option<&str> {
        self.data
            .get(chat_id)
            .and_then(|entry| entry.resume_for_agent(agent, cwd))
    }

    pub fn raw(&self, chat_id: &str) -> Option<&SessionEntry> {
        self.data.get(chat_id)
    }

    /// Legacy compatibility write: record a session without an agent
    /// binding.
    ///
    /// Preserves a per-scope idle-timeout override and writes
    /// `agent_id: None`, matching the pre-multi-agent on-disk format. New
    /// production code must use [`Self::set_agent`].
    pub fn set(&mut self, chat_id: &str, session_id: &str, cwd: &str) -> Result<()> {
        let existing = self.data.get(chat_id);
        let idle = existing.and_then(|entry| entry.idle_timeout_minutes);
        let agent_sessions = existing
            .map(|entry| entry.agent_sessions.clone())
            .unwrap_or_default();
        let title = existing.and_then(|entry| entry.title.clone());
        self.data.insert(
            chat_id.to_string(),
            SessionEntry {
                session_id: Some(session_id.to_string()),
                cwd: Some(cwd.to_string()),
                agent_id: None,
                updated_at: now_ms(),
                idle_timeout_minutes: idle,
                agent_sessions,
                title,
            },
        );
        self.save()
    }

    /// Record a session bound to `agent`, preserving a per-scope idle-timeout
    /// override.
    pub fn set_agent(
        &mut self,
        chat_id: &str,
        agent: ProviderId,
        session_id: &str,
        cwd: &str,
    ) -> Result<()> {
        let existing = self.data.get(chat_id);
        let idle = existing.and_then(|entry| entry.idle_timeout_minutes);
        let mut agent_sessions = existing
            .map(|entry| entry.agent_sessions.clone())
            .unwrap_or_default();
        let title = existing.and_then(|entry| entry.title.clone());
        let now = now_ms();
        agent_sessions.insert(
            agent,
            larkline_contract::model::scope_session::AgentSessionSlot {
                session_id: session_id.to_string(),
                cwd: cwd.to_string(),
                updated_at: now,
            },
        );
        self.data.insert(
            chat_id.to_string(),
            SessionEntry {
                session_id: Some(session_id.to_string()),
                cwd: Some(cwd.to_string()),
                agent_id: Some(agent),
                updated_at: now,
                idle_timeout_minutes: idle,
                agent_sessions,
                title,
            },
        );
        self.save()
    }

    /// Fill `agent_id` for legacy entries that have none.
    ///
    /// Returns the number of entries updated. Does not write to disk; call
    /// [`Self::save`] afterwards or use [`Self::migrate_legacy_agent`].
    /// Idempotent: a second call returns 0.
    pub fn fill_legacy_agent(&mut self, fallback_agent: ProviderId) -> usize {
        let mut filled = 0;
        for entry in self.data.values_mut() {
            if entry.agent_id.is_none() {
                entry.agent_id = Some(fallback_agent);
                filled += 1;
            }
        }
        filled
    }

    /// Fill legacy `agent_id` entries and persist when anything changed.
    ///
    /// Returns the number of entries updated. Idempotent.
    pub fn migrate_legacy_agent(&mut self, fallback_agent: ProviderId) -> Result<usize> {
        let filled = self.fill_legacy_agent(fallback_agent);
        if filled > 0 {
            self.save()?;
        }
        Ok(filled)
    }

    /// Per-scope idle-timeout override in minutes.
    ///
    /// `None` means "follow the global preference"; `Some(0)` means the
    /// watchdog is explicitly disabled for this scope. Port of
    /// `SessionStore.getIdleTimeoutMinutes` in `src/session/store.ts`.
    pub fn idle_timeout_minutes(&self, chat_id: &str) -> Option<u64> {
        self.data
            .get(chat_id)
            .and_then(|entry| entry.idle_timeout_minutes)
    }

    /// Set the per-scope idle-timeout override, keeping any resumable session.
    ///
    /// Values are clamped to `0..=120` like the TypeScript
    /// `setIdleTimeoutMinutes`; `0` disables the watchdog for this scope.
    pub fn set_idle_timeout_minutes(&mut self, chat_id: &str, minutes: u64) -> Result<()> {
        let minutes = minutes.min(120);
        let entry = self
            .data
            .entry(chat_id.to_string())
            .or_insert_with(|| SessionEntry {
                session_id: None,
                cwd: None,
                agent_id: None,
                updated_at: now_ms(),
                idle_timeout_minutes: None,
                ..Default::default()
            });
        entry.idle_timeout_minutes = Some(minutes);
        entry.updated_at = now_ms();
        self.save()
    }

    /// Remove the per-scope idle-timeout override.
    ///
    /// Returns whether an override existed. An entry left with neither a
    /// session, an agent binding nor a timeout is dropped so `sessions.json`
    /// does not accumulate empty shells (the TypeScript store keeps the
    /// shell; it is dropped on the next load there too).
    pub fn clear_idle_timeout_override(&mut self, chat_id: &str) -> Result<bool> {
        let Some(entry) = self.data.get_mut(chat_id) else {
            return Ok(false);
        };
        if entry.idle_timeout_minutes.take().is_none() {
            return Ok(false);
        }
        entry.updated_at = now_ms();
        if !entry.has_state() {
            self.data.remove(chat_id);
        }
        self.save()?;
        Ok(true)
    }

    /// Forget the resumable session but keep the timeout preference and
    /// agent binding.
    pub fn clear(&mut self, chat_id: &str) -> Result<()> {
        match self.data.get(chat_id) {
            None => Ok(()),
            Some(entry)
                if entry.idle_timeout_minutes.is_some()
                    || entry.agent_id.is_some()
                    || entry.title.is_some() =>
            {
                let mut agent_sessions = entry.agent_sessions.clone();
                if let Some(agent) = entry.agent_id {
                    agent_sessions.remove(&agent);
                }
                self.data.insert(
                    chat_id.to_string(),
                    SessionEntry {
                        session_id: None,
                        cwd: None,
                        agent_id: entry.agent_id,
                        updated_at: now_ms(),
                        idle_timeout_minutes: entry.idle_timeout_minutes,
                        agent_sessions,
                        title: entry.title.clone(),
                    },
                );
                self.save()
            }
            Some(_) => {
                self.data.remove(chat_id);
                self.save()
            }
        }
    }

    /// Forget one provider's resumable session binding without touching
    /// another provider's stored native session.
    pub fn clear_agent(&mut self, chat_id: &str, agent: ProviderId) -> Result<()> {
        let Some(mut entry) = self.data.get(chat_id).cloned() else {
            return Ok(());
        };
        let mut changed = entry.agent_sessions.remove(&agent).is_some();
        if entry.agent_id.as_ref() == Some(&agent)
            && (entry.session_id.is_some() || entry.cwd.is_some())
        {
            entry.session_id = None;
            entry.cwd = None;
            changed = true;
        }
        if !changed {
            return Ok(());
        }
        entry.updated_at = now_ms();
        if entry.has_state() {
            self.data.insert(chat_id.to_string(), entry);
        } else {
            self.data.remove(chat_id);
        }
        self.save()
    }

    /// Drop every provider's resumable binding and the title while keeping
    /// only the per-scope idle-timeout preference.
    pub fn clear_all_sessions(&mut self, chat_id: &str) -> Result<()> {
        let Some(entry) = self.data.get(chat_id) else {
            return Ok(());
        };
        let idle = entry.idle_timeout_minutes;
        if idle.is_some() {
            self.data.insert(
                chat_id.to_string(),
                SessionEntry {
                    idle_timeout_minutes: idle,
                    updated_at: now_ms(),
                    ..Default::default()
                },
            );
        } else {
            self.data.remove(chat_id);
        }
        self.save()
    }

    /// Set or clear the local session title for `chat_id`, preserving any
    /// resumable binding and timeout override.
    pub fn set_title(&mut self, chat_id: &str, title: Option<&str>) -> Result<()> {
        let cleaned = title
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(|value| value.chars().take(120).collect::<String>());
        match (cleaned, self.data.get_mut(chat_id)) {
            (Some(title), Some(entry)) => {
                entry.title = Some(title);
                entry.updated_at = now_ms();
                self.save()
            }
            (Some(title), None) => {
                self.data.insert(
                    chat_id.to_string(),
                    SessionEntry {
                        title: Some(title),
                        updated_at: now_ms(),
                        ..Default::default()
                    },
                );
                self.save()
            }
            (None, Some(entry)) => {
                if entry.title.take().is_none() {
                    return Ok(());
                }
                entry.updated_at = now_ms();
                if !entry.has_state() {
                    self.data.remove(chat_id);
                }
                self.save()
            }
            (None, None) => Ok(()),
        }
    }

    /// Atomically write `sessions.json` with mode 0600.
    pub fn save(&self) -> Result<()> {
        let mut bytes =
            serde_json::to_vec_pretty(&self.data).map_err(|e| CoreError::json(&self.path, e))?;
        bytes.push(b'\n');
        write_atomic(&self.path, &bytes, 0o600)
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_resume() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut store = SessionStore::load(&path).unwrap();
        store.set("oc_1", "sess-1", "/work").unwrap();

        let reloaded = SessionStore::load(&path).unwrap();
        assert_eq!(reloaded.resume_for("oc_1", "/work"), Some("sess-1"));
        assert_eq!(reloaded.resume_for("oc_1", "/other"), None);
    }

    #[test]
    fn clear_keeps_timeout_override() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut store = SessionStore::load(&path).unwrap();
        store.set("oc_1", "sess-1", "/work").unwrap();
        store.data.get_mut("oc_1").unwrap().idle_timeout_minutes = Some(5);
        store.clear("oc_1").unwrap();
        let entry = store.raw("oc_1").unwrap();
        assert_eq!(entry.session_id, None);
        assert_eq!(entry.idle_timeout_minutes, Some(5));
    }

    #[test]
    fn drops_empty_entries_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        fs::write(
            &path,
            r#"{"a":{"updatedAt":1},"b":{"sessionId":"s","cwd":"/w","updatedAt":2}}"#,
        )
        .unwrap();
        let store = SessionStore::load(&path).unwrap();
        assert!(store.raw("a").is_none());
        assert!(store.raw("b").is_some());
    }

    #[test]
    fn legacy_json_without_agent_id_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        fs::write(
            &path,
            r#"{"oc_old":{"sessionId":"sess-old","cwd":"/work","updatedAt":42}}"#,
        )
        .unwrap();
        let store = SessionStore::load(&path).unwrap();
        let entry = store.raw("oc_old").unwrap();
        assert_eq!(entry.session_id.as_deref(), Some("sess-old"));
        assert_eq!(entry.cwd.as_deref(), Some("/work"));
        assert_eq!(entry.agent_id, None);
        assert_eq!(entry.updated_at, 42);
        // Legacy lookup still works; agent-scoped lookup waits for migration.
        assert_eq!(store.resume_for("oc_old", "/work"), Some("sess-old"));
        assert_eq!(
            store.resume_for_agent("oc_old", ProviderId::new("claude"), "/work"),
            None
        );
    }

    #[test]
    fn resume_for_agent_requires_both_agent_and_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut store = SessionStore::load(&path).unwrap();
        store
            .set_agent("oc_1", ProviderId::new("claude"), "sess-c", "/work")
            .unwrap();
        store
            .set_agent("oc_1", ProviderId::new("opencode"), "sess-o", "/work")
            .unwrap();
        store.set_idle_timeout_minutes("oc_1", 15).unwrap();

        assert_eq!(
            store.resume_for_agent("oc_1", ProviderId::new("opencode"), "/work"),
            Some("sess-o")
        );
        assert_eq!(
            store.resume_for_agent("oc_1", ProviderId::new("claude"), "/work"),
            Some("sess-c")
        );
        assert_eq!(
            store.resume_for_agent("oc_1", ProviderId::new("opencode"), "/other"),
            None
        );
        assert_eq!(
            store.resume_for_agent("missing", ProviderId::new("opencode"), "/work"),
            None
        );

        let reloaded = SessionStore::load(&path).unwrap();
        let entry = reloaded.raw("oc_1").unwrap();
        assert_eq!(entry.agent_id, Some(ProviderId::new("opencode")));
        assert_eq!(entry.idle_timeout_minutes, Some(15));
        assert_eq!(
            reloaded.resume_for_agent("oc_1", ProviderId::new("opencode"), "/work"),
            Some("sess-o")
        );
        let raw: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["oc_1"]["agentId"], "opencode");
    }

    #[test]
    fn provider_switch_preserves_each_providers_native_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut store = SessionStore::load(&path).unwrap();
        store
            .set_agent("oc_1", ProviderId::new("claude"), "sess-c", "/work")
            .unwrap();
        store
            .set_agent("oc_1", ProviderId::new("opencode"), "sess-o", "/work")
            .unwrap();

        assert_eq!(
            store.resume_for_agent("oc_1", ProviderId::new("claude"), "/work"),
            Some("sess-c")
        );
        assert_eq!(
            store.resume_for_agent("oc_1", ProviderId::new("opencode"), "/work"),
            Some("sess-o")
        );

        let reloaded = SessionStore::load(&path).unwrap();
        assert_eq!(
            reloaded.resume_for_agent("oc_1", ProviderId::new("claude"), "/work"),
            Some("sess-c")
        );
        assert_eq!(
            reloaded.resume_for_agent("oc_1", ProviderId::new("opencode"), "/work"),
            Some("sess-o")
        );

        // Clearing the active provider must not erase another provider's
        // stored native session binding.
        let mut store = reloaded;
        store.clear("oc_1").unwrap();
        assert_eq!(
            store.resume_for_agent("oc_1", ProviderId::new("claude"), "/work"),
            Some("sess-c")
        );
        assert_eq!(
            store.resume_for_agent("oc_1", ProviderId::new("opencode"), "/work"),
            None
        );
    }

    #[test]
    fn clear_agent_only_drops_the_failed_providers_binding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut store = SessionStore::load(&path).unwrap();
        store
            .set_agent("oc_1", ProviderId::new("claude"), "sess-c", "/work")
            .unwrap();
        store
            .set_agent("oc_1", ProviderId::new("omp"), "sess-o", "/work")
            .unwrap();
        store.set_idle_timeout_minutes("oc_1", 15).unwrap();

        store
            .clear_agent("oc_1", ProviderId::new("claude"))
            .unwrap();
        let entry = store.raw("oc_1").unwrap();
        assert_eq!(entry.agent_id, Some(ProviderId::new("omp")));
        assert_eq!(entry.session_id.as_deref(), Some("sess-o"));
        assert_eq!(entry.cwd.as_deref(), Some("/work"));
        assert_eq!(entry.idle_timeout_minutes, Some(15));
        assert_eq!(
            store.resume_for_agent("oc_1", ProviderId::new("claude"), "/work"),
            None
        );
        assert_eq!(
            store.resume_for_agent("oc_1", ProviderId::new("omp"), "/work"),
            Some("sess-o")
        );

        store.clear_agent("oc_1", ProviderId::new("omp")).unwrap();
        let entry = store.raw("oc_1").unwrap();
        assert_eq!(entry.agent_id, Some(ProviderId::new("omp")));
        assert_eq!(entry.session_id, None);
        assert_eq!(entry.idle_timeout_minutes, Some(15));
        assert_eq!(
            store.resume_for_agent("oc_1", ProviderId::new("omp"), "/work"),
            None
        );
    }

    #[test]
    fn legacy_set_and_resume_contract_is_explicit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut store = SessionStore::load(&path).unwrap();

        // Legacy `set` writes no agent binding.
        store.set("oc_1", "sess-1", "/work").unwrap();
        assert_eq!(store.raw("oc_1").unwrap().agent_id, None);
        assert_eq!(
            store.resume_for_agent("oc_1", ProviderId::new("claude"), "/work"),
            None
        );

        // Once `set_agent` has written an agentId, the legacy `resume_for`
        // wrapper still matches by cwd only (agents are ignored).
        store
            .set_agent("oc_1", ProviderId::new("opencode"), "sess-2", "/work")
            .unwrap();
        assert_eq!(store.resume_for("oc_1", "/work"), Some("sess-2"));
        assert_eq!(store.resume_for("oc_1", "/other"), None);
        assert_eq!(
            store.resume_for_agent("oc_1", ProviderId::new("opencode"), "/work"),
            Some("sess-2")
        );
        assert_eq!(
            store.resume_for_agent("oc_1", ProviderId::new("claude"), "/work"),
            None
        );
    }

    #[test]
    fn fill_and_migrate_legacy_agent_are_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        fs::write(
            &path,
            r#"{
                "a": {"sessionId":"sess-a","cwd":"/a","updatedAt":1},
                "b": {"sessionId":"sess-b","cwd":"/b","agentId":"codex","updatedAt":2}
            }"#,
        )
        .unwrap();

        // In-memory fill reports only legacy entries and does not write.
        let mut store = SessionStore::load(&path).unwrap();
        assert_eq!(store.fill_legacy_agent(ProviderId::new("claude")), 1);
        assert_eq!(
            store.raw("a").unwrap().agent_id,
            Some(ProviderId::new("claude"))
        );
        assert_eq!(
            store.raw("b").unwrap().agent_id,
            Some(ProviderId::new("codex"))
        );
        assert_eq!(store.fill_legacy_agent(ProviderId::new("claude")), 0);
        let before_reload = SessionStore::load(&path).unwrap();
        assert_eq!(before_reload.raw("a").unwrap().agent_id, None);

        // migrate helper fills and persists atomically; second run is a no-op.
        fs::write(
            &path,
            r#"{"a":{"sessionId":"sess-a","cwd":"/a","updatedAt":1}}"#,
        )
        .unwrap();
        let mut store = SessionStore::load(&path).unwrap();
        assert_eq!(
            store
                .migrate_legacy_agent(ProviderId::new("claude"))
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .migrate_legacy_agent(ProviderId::new("claude"))
                .unwrap(),
            0
        );
        let reloaded = SessionStore::load(&path).unwrap();
        assert_eq!(
            reloaded.raw("a").unwrap().agent_id,
            Some(ProviderId::new("claude"))
        );
        assert_eq!(
            reloaded.resume_for_agent("a", ProviderId::new("claude"), "/a"),
            Some("sess-a")
        );
    }

    #[test]
    fn clear_preserves_timeout_and_agent_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut store = SessionStore::load(&path).unwrap();
        store
            .set_agent("oc_1", ProviderId::new("codex"), "sess-1", "/work")
            .unwrap();
        store.set_idle_timeout_minutes("oc_1", 5).unwrap();
        store.clear("oc_1").unwrap();
        let entry = store.raw("oc_1").unwrap();
        assert_eq!(entry.session_id, None);
        assert_eq!(entry.cwd, None);
        assert_eq!(entry.agent_id, Some(ProviderId::new("codex")));
        assert_eq!(entry.idle_timeout_minutes, Some(5));
        assert_eq!(
            store.resume_for_agent("oc_1", ProviderId::new("codex"), "/work"),
            None
        );

        let reloaded = SessionStore::load(&path).unwrap();
        let entry = reloaded.raw("oc_1").unwrap();
        assert_eq!(entry.agent_id, Some(ProviderId::new("codex")));
        assert_eq!(entry.idle_timeout_minutes, Some(5));

        // Even without a timeout, clearing keeps the agent binding.
        store
            .set_agent("oc_2", ProviderId::new("opencode"), "sess-2", "/work")
            .unwrap();
        store.clear("oc_2").unwrap();
        let entry = store.raw("oc_2").unwrap();
        assert_eq!(entry.session_id, None);
        assert_eq!(entry.agent_id, Some(ProviderId::new("opencode")));
        let reloaded = SessionStore::load(&path).unwrap();
        assert_eq!(
            reloaded.raw("oc_2").unwrap().agent_id,
            Some(ProviderId::new("opencode"))
        );
    }

    #[test]
    fn idle_timeout_override_survives_a_session_write_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut store = SessionStore::load(&path).unwrap();

        store.set("oc_1", "sess-1", "/work").unwrap();
        store.set_idle_timeout_minutes("oc_1", 15).unwrap();
        assert_eq!(store.idle_timeout_minutes("oc_1"), Some(15));
        // The resumable session is untouched.
        assert_eq!(store.resume_for("oc_1", "/work"), Some("sess-1"));

        // `/new` keeps the override.
        store.clear("oc_1").unwrap();
        assert_eq!(store.idle_timeout_minutes("oc_1"), Some(15));

        // Values are clamped, `0` means "off".
        store.set_idle_timeout_minutes("oc_1", 999).unwrap();
        assert_eq!(store.idle_timeout_minutes("oc_1"), Some(120));
        store.set_idle_timeout_minutes("oc_1", 0).unwrap();
        assert_eq!(store.idle_timeout_minutes("oc_1"), Some(0));

        let reloaded = SessionStore::load(&path).unwrap();
        assert_eq!(reloaded.idle_timeout_minutes("oc_1"), Some(0));
    }

    #[test]
    fn clearing_the_override_removes_empty_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut store = SessionStore::load(&path).unwrap();

        // A timeout-only entry is kept while set, removed when cleared.
        store.set_idle_timeout_minutes("oc_1", 5).unwrap();
        assert!(store.raw("oc_1").is_some());
        assert!(store.clear_idle_timeout_override("oc_1").unwrap());
        assert!(store.raw("oc_1").is_none());

        // Clearing when nothing is set reports false and does not write.
        assert!(!store.clear_idle_timeout_override("oc_1").unwrap());

        // A resumable session survives the clear.
        store.set("oc_2", "sess-2", "/work").unwrap();
        store.set_idle_timeout_minutes("oc_2", 5).unwrap();
        assert!(store.clear_idle_timeout_override("oc_2").unwrap());
        assert_eq!(store.idle_timeout_minutes("oc_2"), None);
        assert_eq!(store.resume_for("oc_2", "/work"), Some("sess-2"));
    }

    #[test]
    fn atomic_save_uses_0600_and_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut store = SessionStore::load(&path).unwrap();
        store
            .set_agent("oc_1", ProviderId::new("claude"), "sess-1", "/work")
            .unwrap();
        store
            .set_agent("oc_2", ProviderId::new("opencode"), "sess-2", "/other")
            .unwrap();
        store.clear("oc_1").unwrap();

        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
