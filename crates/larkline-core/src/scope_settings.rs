//! Per-scope session settings (`scope-settings.json`).
//!
//! A scope is a chat, topic thread, document-comment scope or meeting scope
//! key. Settings created by `/new` (project/cwd, agent, model, effort) live
//! here; legacy `workspaces.json` and profile defaults remain as fallbacks
//! when an entry is absent.
//!
//! Like `workspaces.json`, malformed JSON and invalid entries are ignored on
//! load so a hand-edited file cannot stop the bridge from starting; the next
//! mutation rewrites the file atomically.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atomic::write_atomic;
use crate::config::AgentKind;
use crate::error::{CoreError, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ScopeSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<AgentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
}

impl ScopeSettings {
    /// Whether every field is unset. Empty entries are dropped on load and
    /// removed by `ScopeSettingsStore::set`.
    pub fn is_empty(&self) -> bool {
        self.project_name.is_none()
            && self.cwd.is_none()
            && self.agent_id.is_none()
            && self.model.is_none()
            && self.effort.is_none()
            && self.created_at.is_none()
            && self.created_by.is_none()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScopeSettingsStore {
    path: PathBuf,
    entries: BTreeMap<String, ScopeSettings>,
}

impl ScopeSettingsStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            entries: BTreeMap::new(),
        }
    }

    /// Load `scope-settings.json`, tolerating missing/empty/malformed files
    /// and invalid entries.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let mut store = Self::new(path);
        let bytes = match fs::read(&store.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(store),
            Err(err) => return Err(CoreError::io(&store.path, err)),
        };
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(store);
        }

        let value: Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(
                    path = %store.path.display(),
                    error = %err,
                    "ignoring malformed scope settings file"
                );
                return Ok(store);
            }
        };
        store.ingest(&value);
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self, scope: &str) -> Option<&ScopeSettings> {
        self.entries.get(scope)
    }

    /// Every scope entry, ordered by scope key.
    pub fn entries(&self) -> &BTreeMap<String, ScopeSettings> {
        &self.entries
    }

    /// Insert or replace the settings for `scope`.
    ///
    /// An all-empty `settings` removes the entry instead of persisting an
    /// empty shell. Non-empty changes are written immediately; `save()`
    /// remains available as an explicit flush.
    pub fn set(&mut self, scope: &str, settings: ScopeSettings) -> Result<()> {
        validate_scope(scope)?;
        if settings.is_empty() {
            if self.entries.remove(scope).is_some() {
                self.save()?;
            }
            return Ok(());
        }
        self.entries.insert(scope.to_string(), settings);
        self.save()
    }

    /// Remove a scope entry. Returns whether an entry existed.
    pub fn remove(&mut self, scope: &str) -> Result<bool> {
        if self.entries.remove(scope).is_none() {
            return Ok(false);
        }
        self.save()?;
        Ok(true)
    }

    /// Atomically write `scope-settings.json` with mode 0600.
    pub fn save(&self) -> Result<()> {
        let mut bytes =
            serde_json::to_vec_pretty(&self.entries).map_err(|e| CoreError::json(&self.path, e))?;
        bytes.push(b'\n');
        write_atomic(&self.path, &bytes, 0o600)
    }

    fn ingest(&mut self, value: &Value) {
        let Some(root) = value.as_object() else {
            tracing::warn!(
                path = %self.path.display(),
                "ignoring scope settings file with a non-object root"
            );
            return;
        };
        for (scope, raw) in root {
            if !is_valid_scope(scope) {
                continue;
            }
            let settings: ScopeSettings = match serde_json::from_value(raw.clone()) {
                Ok(settings) => settings,
                Err(_) => continue,
            };
            if settings.is_empty() {
                continue;
            }
            self.entries.insert(scope.clone(), settings);
        }
    }
}

fn is_valid_scope(scope: &str) -> bool {
    !scope.trim().is_empty() && !scope.chars().any(char::is_control)
}

fn validate_scope(scope: &str) -> Result<()> {
    if is_valid_scope(scope) {
        Ok(())
    } else {
        Err(CoreError::Message("scope key is empty or invalid".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_path() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scope-settings.json");
        (dir, path)
    }

    fn sample() -> ScopeSettings {
        ScopeSettings {
            project_name: Some("app".into()),
            cwd: Some("/work/app".into()),
            agent_id: Some(AgentKind::Opencode),
            model: Some("model-x".into()),
            effort: Some("high".into()),
            created_at: Some(1_700_000_000_000),
            created_by: Some("ou_admin".into()),
        }
    }

    #[test]
    fn roundtrip_and_same_scope_overwrites() {
        let (_dir, path) = temp_path();
        let mut store = ScopeSettingsStore::load(&path).unwrap();
        assert_eq!(store.path(), path);
        assert!(store.entries().is_empty());
        assert!(store.get("oc_1").is_none());

        store.set("oc_1", sample()).unwrap();
        store
            .set(
                "oc_2",
                ScopeSettings {
                    cwd: Some("/other".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(store.entries().len(), 2);

        // Same scope replaces the whole entry.
        let mut updated = sample();
        updated.agent_id = Some(AgentKind::Claude);
        updated.model = None;
        updated.effort = None;
        store.set("oc_1", updated.clone()).unwrap();
        assert_eq!(store.entries().len(), 2);
        assert_eq!(store.get("oc_1"), Some(&updated));

        let reloaded = ScopeSettingsStore::load(&path).unwrap();
        assert_eq!(reloaded.get("oc_1"), Some(&updated));
        assert_eq!(reloaded.get("oc_2").unwrap().cwd.as_deref(), Some("/other"));
        assert_eq!(reloaded.entries().len(), 2);

        // Exact camelCase JSON shape, keyed by scope.
        let raw: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["oc_1"]["projectName"], "app");
        assert_eq!(raw["oc_1"]["agentId"], "claude");
        assert_eq!(raw["oc_1"]["createdAt"], 1_700_000_000_000u64);
        assert!(raw["oc_1"].get("model").is_none());
        assert_eq!(raw["oc_2"]["cwd"], "/other");

        assert!(reloaded_remove(&path));
        assert!(!store.remove("missing").unwrap());
    }

    fn reloaded_remove(path: &Path) -> bool {
        let mut store = ScopeSettingsStore::load(path).unwrap();
        let removed = store.remove("oc_2").unwrap();
        assert_eq!(ScopeSettingsStore::load(path).unwrap().entries().len(), 1);
        removed
    }

    #[test]
    fn drops_bad_entries_and_empty_shells() {
        let (_dir, path) = temp_path();
        fs::write(
            &path,
            r#"{
                "good": { "cwd": "/work/good", "agentId": "opencode", "extra": true },
                "bad-agent": { "cwd": "/work/bad", "agentId": "unknown-agent" },
                "bad-type": { "cwd": 7 },
                "empty-object": {},
                "empty-strings": { "cwd": null },
                "": { "cwd": "/empty-key" },
                "scalar": 3
            }"#,
        )
        .unwrap();
        let store = ScopeSettingsStore::load(&path).unwrap();
        assert_eq!(store.entries().len(), 1);
        assert_eq!(
            store.get("good").unwrap().cwd.as_deref(),
            Some("/work/good")
        );
        assert_eq!(
            store.get("good").unwrap().agent_id,
            Some(AgentKind::Opencode)
        );
        assert!(store.get("bad-agent").is_none());
        assert!(store.get("empty-object").is_none());

        for garbage in ["not json", "{", "[]", "null", "3"] {
            fs::write(&path, garbage).unwrap();
            let store = ScopeSettingsStore::load(&path).unwrap();
            assert!(store.entries().is_empty(), "{garbage:?}");
        }
        for empty in ["", "  \n\t "] {
            fs::write(&path, empty).unwrap();
            assert!(
                ScopeSettingsStore::load(&path)
                    .unwrap()
                    .entries()
                    .is_empty()
            );
        }

        let (_dir2, missing) = temp_path();
        let empty = ScopeSettingsStore::load(&missing).unwrap();
        assert!(empty.entries().is_empty());
        assert!(!missing.exists());
    }

    #[test]
    fn rejects_empty_scope_and_cleans_empty_settings() {
        let (_dir, path) = temp_path();
        let mut store = ScopeSettingsStore::load(&path).unwrap();
        assert!(store.set("", sample()).is_err());
        assert!(store.set("   ", sample()).is_err());
        assert!(store.set("bad\nscope", sample()).is_err());
        assert!(!path.exists());

        store.set("oc_1", sample()).unwrap();
        // Setting an all-empty struct removes the stored entry.
        store.set("oc_1", ScopeSettings::default()).unwrap();
        assert!(store.get("oc_1").is_none());
        assert!(
            ScopeSettingsStore::load(&path)
                .unwrap()
                .entries()
                .is_empty()
        );

        // Setting empty on an unknown scope does not create a file.
        let (_dir2, path2) = temp_path();
        let mut fresh = ScopeSettingsStore::load(&path2).unwrap();
        fresh.set("oc_x", ScopeSettings::default()).unwrap();
        assert!(!path2.exists());
    }

    #[test]
    fn atomic_save_uses_0600_and_leaves_no_temp_files() {
        let (dir, path) = temp_path();
        let mut store = ScopeSettingsStore::load(&path).unwrap();
        for i in 0..4 {
            store
                .set(
                    &format!("oc_{i}"),
                    ScopeSettings {
                        cwd: Some(format!("/work/{i}")),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        store.save().unwrap();
        assert_eq!(ScopeSettingsStore::load(&path).unwrap().entries().len(), 4);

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

    #[test]
    fn serializes_scope_settings_with_camel_case() {
        assert_eq!(
            serde_json::to_value(sample()).unwrap(),
            json!({
                "projectName": "app",
                "cwd": "/work/app",
                "agentId": "opencode",
                "model": "model-x",
                "effort": "high",
                "createdAt": 1_700_000_000_000u64,
                "createdBy": "ou_admin"
            })
        );
        assert!(ScopeSettings::default().is_empty());
        assert_eq!(
            serde_json::to_value(ScopeSettings::default()).unwrap(),
            json!({})
        );
    }
}
