//! Local native-session history readers for `/resume` listing.
//!
//! Claude Code and Codex store their own session transcripts under the user's
//! home directory. These readers extract only the small metadata needed by the
//! session catalog (id, cwd, title, mtime); they never return transcript text.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use larkline_contract::ports::agent::AgentSessionSummary;
use serde_json::Value;

const MAX_LINES_PER_FILE: usize = 120;
const MAX_SESSIONS: usize = 100;
const MAX_SCAN_FILES: usize = 5000;
const MAX_DEPTH: usize = 8;
const MAX_CACHE_ENTRIES: usize = 4096;

#[derive(Clone)]
struct CachedMeta {
    id: String,
    cwd: Option<String>,
    title: Option<String>,
}

#[derive(Clone)]
struct CachedFile {
    mtime_ms: i64,
    meta: Option<CachedMeta>,
}

fn history_cache() -> &'static Mutex<HashMap<PathBuf, CachedFile>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedFile>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn list_sessions(
    root: &Path,
    cwd: &Path,
    source: &str,
    session_id: impl Fn(&Value) -> Option<String>,
    cwd_of: impl Fn(&Value) -> Option<String>,
    title_of: impl Fn(&Value) -> Option<String>,
) -> Vec<AgentSessionSummary> {
    let target = normalize_path(cwd);
    let mut files = Vec::new();
    collect_jsonl(root, 0, &mut files);
    files.sort_by_key(|path| file_mtime_ms(path));
    files.reverse();
    let mut sessions = Vec::new();
    for path in files {
        let mtime_ms = file_mtime_ms(&path);
        let cached = history_cache()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&path)
            .filter(|entry| entry.mtime_ms == mtime_ms)
            .cloned();
        let meta = match cached {
            Some(entry) => entry.meta,
            None => {
                let parsed = read_metadata(&path, &session_id, &cwd_of, &title_of)
                    .map(|(id, cwd, title)| CachedMeta { id, cwd, title });
                let mut cache = history_cache()
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if cache.len() >= MAX_CACHE_ENTRIES {
                    cache.clear();
                }
                cache.insert(
                    path.clone(),
                    CachedFile {
                        mtime_ms,
                        meta: parsed.clone(),
                    },
                );
                parsed
            }
        };
        let Some(meta) = meta else {
            continue;
        };
        if meta
            .cwd
            .as_deref()
            .is_none_or(|value| normalize_path(Path::new(value)) != target)
        {
            continue;
        }
        sessions.push(AgentSessionSummary {
            id: meta.id,
            title: meta.title,
            updated_at: Some(mtime_ms),
            source: Some(source.to_string()),
        });
        if sessions.len() >= MAX_SESSIONS {
            break;
        }
    }
    sessions
}

pub fn list_claude_sessions(home: &Path, cwd: &Path) -> Vec<AgentSessionSummary> {
    let root = home.join(".claude").join("projects");
    list_sessions(
        &root,
        cwd,
        "native:claude",
        |value| string_at(value, "/sessionId").or_else(|| string_at(value, "/session_id")),
        |value| string_at(value, "/cwd"),
        |value| {
            if string_at(value, "/type").as_deref() != Some("user") {
                return None;
            }
            extract_title(value.pointer("/message/content"))
        },
    )
}

pub fn list_codex_sessions(home: &Path, cwd: &Path) -> Vec<AgentSessionSummary> {
    let root = home.join(".codex").join("sessions");
    list_sessions(
        &root,
        cwd,
        "native:codex",
        |value| {
            value
                .pointer("/payload/session_id")
                .and_then(Value::as_str)
                .or_else(|| value.pointer("/payload/id").and_then(Value::as_str))
                .map(str::to_string)
        },
        |value| {
            value
                .pointer("/payload/cwd")
                .and_then(Value::as_str)
                .map(str::to_string)
        },
        |value| {
            let payload_type = value.pointer("/payload/type").and_then(Value::as_str);
            if payload_type == Some("message")
                && value.pointer("/payload/role").and_then(Value::as_str) == Some("user")
            {
                return extract_title(value.pointer("/payload/content"));
            }
            if payload_type == Some("user_message") {
                return extract_title(value.pointer("/payload/message"));
            }
            None
        },
    )
}

fn normalize_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn file_mtime_ms(path: &Path) -> i64 {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| {
            (duration.as_secs() as i64).saturating_mul(1000) + i64::from(duration.subsec_millis())
        })
        .unwrap_or(0)
}

fn collect_jsonl(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_DEPTH || out.len() >= MAX_SCAN_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_SCAN_FILES {
            break;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl(&path, depth + 1, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
            out.push(path);
        }
    }
}

fn read_metadata(
    path: &Path,
    session_id: &impl Fn(&Value) -> Option<String>,
    cwd_of: &impl Fn(&Value) -> Option<String>,
    title_of: &impl Fn(&Value) -> Option<String>,
) -> Option<(String, Option<String>, Option<String>)> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    let mut id = None;
    let mut cwd = None;
    let mut title = None;
    let mut sidechain = false;
    for line in reader.lines().take(MAX_LINES_PER_FILE) {
        let Ok(line) = line else {
            break;
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            sidechain = true;
            break;
        }
        if id.is_none() {
            id = session_id(&value);
        }
        if cwd.is_none() {
            cwd = cwd_of(&value);
        }
        if title.is_none() {
            title = title_of(&value);
        }
        if id.is_some() && cwd.is_some() && title.is_some() {
            break;
        }
    }
    if sidechain {
        return None;
    }
    let mut id = id?;
    if id.trim().is_empty() {
        id = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_string();
    }
    Some((id, cwd, title))
}

fn string_at(value: &Value, pointer: &str) -> Option<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
}

fn extract_title(value: Option<&Value>) -> Option<String> {
    let value = value?;
    let text = match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                item.get("text")
                    .or_else(|| item.get("content"))
                    .and_then(Value::as_str)
            })
            .collect::<Vec<_>>()
            .join(" "),
        Value::Object(item) => item
            .get("text")
            .or_else(|| item.get("content"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        _ => String::new(),
    };
    let title = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() {
        return None;
    }
    let masked = larkline_kernel::domain::text::mask_emails(&title);
    Some(masked.chars().take(80).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    #[test]
    fn lists_claude_sessions_for_matching_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let cwd = home.join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let cwd_str = cwd.to_string_lossy();
        write(
            &home.join(".claude/projects/proj/session-1.jsonl"),
            &format!(
                "{}\n{}\n",
                serde_json::json!({"type":"system","sessionId":"claude-1"}),
                serde_json::json!({"type":"user","cwd":cwd_str,"message":{"content":"fix the login bug"}}),
            ),
        );
        write(
            &home.join(".claude/projects/proj/other.jsonl"),
            &format!(
                "{}\n{}\n",
                serde_json::json!({"type":"system","sessionId":"claude-2"}),
                serde_json::json!({"type":"user","cwd":"/other","message":{"content":"other"}}),
            ),
        );
        let sessions = list_claude_sessions(home, &cwd);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "claude-1");
        assert_eq!(sessions[0].title.as_deref(), Some("fix the login bug"));
        assert!(sessions[0].updated_at.is_some());
    }

    #[test]
    fn lists_codex_sessions_for_matching_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let cwd = home.join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let cwd_str = cwd.to_string_lossy();
        write(
            &home.join(".codex/sessions/2026/01/01/rollout-one.jsonl"),
            &format!(
                "{}\n{}\n",
                serde_json::json!({"type":"session_meta","payload":{"id":"codex-1","cwd":cwd_str}}),
                serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"add a test"}]}}),
            ),
        );
        write(
            &home.join(".codex/sessions/2026/01/01/rollout-two.jsonl"),
            &format!(
                "{}\n",
                serde_json::json!({"type":"session_meta","payload":{"id":"codex-2","cwd":"/other"}}),
            ),
        );
        let sessions = list_codex_sessions(home, &cwd);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "codex-1");
        assert_eq!(sessions[0].title.as_deref(), Some("add a test"));
    }
    #[test]
    fn skips_sidechains_and_masks_titles() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let cwd = home.join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let cwd_str = cwd.to_string_lossy();
        write(
            &home.join(".claude/projects/proj/sidechain.jsonl"),
            &format!(
                "{}\n{}\n",
                serde_json::json!({"type":"user","isSidechain":true,"sessionId":"side","cwd":cwd_str}),
                serde_json::json!({"type":"user","isSidechain":true,"cwd":cwd_str,"message":{"content":"side task"}}),
            ),
        );
        let long = format!("fix login for user test@example.com {}", "x".repeat(120));
        write(
            &home.join(".claude/projects/proj/main.jsonl"),
            &format!(
                "{}\n{}\n",
                serde_json::json!({"type":"system","sessionId":"main-1"}),
                serde_json::json!({"type":"user","cwd":cwd_str,"message":{"content":long}}),
            ),
        );
        let sessions = list_claude_sessions(home, &cwd);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "main-1");
        let title = sessions[0].title.as_deref().unwrap_or_default();
        assert!(!title.contains("test@example.com"), "{title}");
        assert!(title.chars().count() <= 80, "{title}");
    }
}
