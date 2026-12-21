//! Saved projects (`projects.json`).
//!
//! A project maps a human-friendly name to a directory. Both the path the
//! user supplied and the canonical `realpath` are stored so the UI can show
//! the friendly path while session resolution uses the resolved directory.
//!
//! Like `workspaces.json`, this is convenience state: a missing, empty,
//! malformed or partially hand-edited file must never stop the bridge from
//! starting. Bad entries are ignored on load and repaired by the next write.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atomic::write_atomic;
use crate::error::{CoreError, Result};

/// Maximum project name length, in Unicode scalar values.
pub const MAX_PROJECT_NAME_CHARS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectEntry {
    pub name: String,
    pub path: String,
    pub realpath: String,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Default)]
pub struct ProjectStore {
    path: PathBuf,
    entries: BTreeMap<String, ProjectEntry>,
}

impl ProjectStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            entries: BTreeMap::new(),
        }
    }

    /// Load `projects.json`, tolerating missing files, empty files, malformed
    /// JSON and invalid entries.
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
                    "ignoring malformed projects file"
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

    pub fn get(&self, name: &str) -> Option<&ProjectEntry> {
        self.entries.get(name)
    }

    /// Every saved project, ordered by name.
    pub fn list(&self) -> Vec<&ProjectEntry> {
        self.entries.values().collect()
    }

    /// All saved projects as a name-keyed map.
    pub fn entries(&self) -> &BTreeMap<String, ProjectEntry> {
        &self.entries
    }

    /// Insert or replace the project named `name`.
    ///
    /// The mutation is written to disk immediately; `save()` remains available
    /// as an explicit flush.
    pub fn upsert(
        &mut self,
        name: impl AsRef<str>,
        path: impl AsRef<str>,
        realpath: impl AsRef<str>,
        now_ms: u64,
    ) -> Result<()> {
        let name = name.as_ref();
        let path = path.as_ref();
        let realpath = realpath.as_ref();
        validate_project_name(name)?;
        validate_project_path("path", path)?;
        validate_project_path("realpath", realpath)?;
        self.entries.insert(
            name.to_string(),
            ProjectEntry {
                name: name.to_string(),
                path: path.to_string(),
                realpath: realpath.to_string(),
                updated_at: now_ms,
            },
        );
        self.save()
    }

    /// Remove a project. Returns whether an entry existed.
    pub fn remove(&mut self, name: &str) -> Result<bool> {
        if self.entries.remove(name).is_none() {
            return Ok(false);
        }
        self.save()?;
        Ok(true)
    }

    /// Atomically write `projects.json` with mode 0600.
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
                "ignoring projects file with a non-object root"
            );
            return;
        };
        for (name, raw) in root {
            if !is_valid_project_name(name) {
                continue;
            }
            if let Some(entry_name) = raw.get("name").and_then(Value::as_str)
                && entry_name != name
            {
                continue;
            }
            let Some(path) = raw.get("path").and_then(Value::as_str) else {
                continue;
            };
            let Some(realpath) = raw.get("realpath").and_then(Value::as_str) else {
                continue;
            };
            let Some(updated_at) = raw.get("updatedAt").and_then(Value::as_u64) else {
                continue;
            };
            if validate_project_path("path", path).is_err()
                || validate_project_path("realpath", realpath).is_err()
            {
                continue;
            }
            self.entries.insert(
                name.clone(),
                ProjectEntry {
                    name: name.clone(),
                    path: path.to_string(),
                    realpath: realpath.to_string(),
                    updated_at,
                },
            );
        }
    }
}

/// Check whether `name` is a valid project name.
///
/// Names must be non-empty, trimmed, at most [`MAX_PROJECT_NAME_CHARS`]
/// characters, and must not contain control characters, newlines or path
/// separators. `.` and `..` are rejected as well.
pub fn is_valid_project_name(name: &str) -> bool {
    if name.trim().is_empty() || name.trim() != name {
        return false;
    }
    if name == "." || name == ".." {
        return false;
    }
    if name.chars().count() > MAX_PROJECT_NAME_CHARS {
        return false;
    }
    !name
        .chars()
        .any(|c| c.is_control() || matches!(c, '/' | '\\'))
}

/// Validate a project name, returning a user-facing error when invalid.
pub fn validate_project_name(name: &str) -> Result<()> {
    if is_valid_project_name(name) {
        Ok(())
    } else {
        Err(CoreError::Message(format!(
            "invalid project name: {name:?} (must be 1..={MAX_PROJECT_NAME_CHARS} characters, no path separators or control characters)"
        )))
    }
}

fn validate_project_path(kind: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(CoreError::Message(format!(
            "project {kind} is empty or contains control characters"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_path() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("projects.json");
        (dir, path)
    }

    #[test]
    fn roundtrip_and_same_name_overwrites() {
        let (_dir, path) = temp_path();
        let mut store = ProjectStore::load(&path).unwrap();
        assert_eq!(store.path(), path);
        assert!(store.list().is_empty());
        assert!(store.get("app").is_none());

        store
            .upsert("app", "/home/u/app", "/home/u/app", 1_000)
            .unwrap();
        store
            .upsert("docs", "~/docs", "/home/u/docs", 2_000)
            .unwrap();
        assert_eq!(store.list().len(), 2);
        assert_eq!(
            store
                .list()
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            vec!["app", "docs"]
        );

        // Same name replaces the entry instead of duplicating it.
        store
            .upsert("app", "/srv/app", "/srv/app-real", 3_000)
            .unwrap();
        assert_eq!(store.list().len(), 2);
        let entry = store.get("app").unwrap();
        assert_eq!(entry.path, "/srv/app");
        assert_eq!(entry.realpath, "/srv/app-real");
        assert_eq!(entry.updated_at, 3_000);

        let reloaded = ProjectStore::load(&path).unwrap();
        assert_eq!(reloaded.list().len(), 2);
        assert_eq!(reloaded.get("app"), Some(entry));
        assert_eq!(reloaded.get("docs").unwrap().realpath, "/home/u/docs");

        // Exact camelCase JSON shape, keyed by project name.
        let raw: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["docs"]["name"], "docs");
        assert_eq!(raw["docs"]["realpath"], "/home/u/docs");
        assert_eq!(raw["docs"]["updatedAt"], 2_000);

        assert!(reloaded_remove(&path));
        assert!(!store.remove("missing").unwrap());
    }

    fn reloaded_remove(path: &Path) -> bool {
        let mut store = ProjectStore::load(path).unwrap();
        let removed = store.remove("docs").unwrap();
        assert_eq!(ProjectStore::load(path).unwrap().list().len(), 1);
        removed
    }

    #[test]
    fn drops_bad_entries_and_tolerates_bad_json() {
        let (_dir, path) = temp_path();
        fs::write(
            &path,
            r#"{
                "good": { "name": "good", "path": "/work/good", "realpath": "/real/good", "updatedAt": 7, "extra": 1 },
                "mismatch": { "name": "other", "path": "/work/x", "realpath": "/real/x", "updatedAt": 1 },
                "missing-fields": { "path": "/work/x" },
                "empty-path": { "name": "empty-path", "path": "   ", "realpath": "/real/x", "updatedAt": 1 },
                "bad/name": { "name": "bad/name", "path": "/work/x", "realpath": "/real/x", "updatedAt": 1 },
                "scalar": 3,
                "no-name": { "path": "/work/y", "realpath": "/real/y", "updatedAt": 2 }
            }"#,
        )
        .unwrap();
        let store = ProjectStore::load(&path).unwrap();
        let names: Vec<_> = store.list().iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["good", "no-name"]);
        assert_eq!(store.get("good").unwrap().realpath, "/real/good");
        assert_eq!(store.get("no-name").unwrap().path, "/work/y");

        for garbage in ["not json", "{", "[]", "null", "3"] {
            fs::write(&path, garbage).unwrap();
            let store = ProjectStore::load(&path).unwrap();
            assert!(store.list().is_empty(), "{garbage:?}");
        }

        // Empty and whitespace-only files are empty stores.
        for empty in ["", "  \n\t "] {
            fs::write(&path, empty).unwrap();
            assert!(ProjectStore::load(&path).unwrap().list().is_empty());
        }

        // Missing file is an empty store and does not create the file.
        let (_dir2, missing) = temp_path();
        let empty = ProjectStore::load(&missing).unwrap();
        assert!(empty.list().is_empty());
        assert!(!missing.exists());
    }

    #[test]
    fn rejects_invalid_names_and_paths() {
        let (_dir, path) = temp_path();
        let mut store = ProjectStore::load(&path).unwrap();
        for bad in [
            "",
            "   ",
            " leading",
            "trailing ",
            ".",
            "..",
            "a/b",
            "a\\b",
            "line\nbreak",
            "tab\there",
            "\u{0000}",
        ] {
            assert!(
                validate_project_name(bad).is_err(),
                "{bad:?} should be rejected"
            );
            assert!(store.upsert(bad, "/work", "/work", 1).is_err(), "{bad:?}");
        }
        assert!(!is_valid_project_name(
            &"x".repeat(MAX_PROJECT_NAME_CHARS + 1)
        ));
        assert!(is_valid_project_name(&"x".repeat(MAX_PROJECT_NAME_CHARS)));
        assert!(store.upsert("ok", " ", "/work", 1).is_err());
        assert!(store.upsert("ok", "/work", "", 1).is_err());
        assert!(store.upsert("ok", "/work\n", "/work", 1).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn atomic_save_uses_0600_and_leaves_no_temp_files() {
        let (dir, path) = temp_path();
        let mut store = ProjectStore::load(&path).unwrap();
        for i in 0..4 {
            store
                .upsert(
                    format!("p{i}"),
                    format!("/work/{i}"),
                    format!("/real/{i}"),
                    i,
                )
                .unwrap();
        }
        // Explicit save is idempotent and keeps the same format.
        store.save().unwrap();
        let reloaded = ProjectStore::load(&path).unwrap();
        assert_eq!(reloaded.list().len(), 4);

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
    fn serializes_entry_fields_with_camel_case() {
        let entry = ProjectEntry {
            name: "demo".into(),
            path: "/w".into(),
            realpath: "/real".into(),
            updated_at: 42,
        };
        assert_eq!(
            serde_json::to_value(&entry).unwrap(),
            json!({ "name": "demo", "path": "/w", "realpath": "/real", "updatedAt": 42 })
        );
    }
}
