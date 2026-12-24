//! Local native-session history readers for `/resume` listing.
//!
//! Claude Code and Codex store their own session transcripts under the user's
//! home directory. These readers extract only the small metadata needed by the
//! session catalog (id, cwd, title, mtime); they never return transcript text.

use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use larkline_core::ports::agent::AgentSessionSummary;
use serde_json::Value;

const MAX_LINES_PER_FILE: usize = 120;
const MAX_SESSIONS: usize = 100;

fn list_sessions(
    root: &Path,
    cwd: &Path,
    session_id: impl Fn(&Value) -> Option<String>,
    cwd_of: impl Fn(&Value) -> Option<String>,
    title_of: impl Fn(&Value) -> Option<String>,
) -> Vec<AgentSessionSummary> {
    let target = normalize_path(cwd);
    let mut files = Vec::new();
    collect_jsonl(root, &mut files);
    files.sort_by_key(|path| file_mtime_ms(path));
    files.reverse();
    let mut sessions = Vec::new();
    for path in files {
        let Some((id, session_cwd, title)) = read_metadata(&path, &session_id, &cwd_of, &title_of)
        else {
            continue;
        };
        if session_cwd
            .as_deref()
            .is_none_or(|value| normalize_path(Path::new(value)) != target)
        {
            continue;
        }
        let updated_at = file_mtime_ms(&path);
        sessions.push(AgentSessionSummary {
            id,
            title,
            updated_at: Some(updated_at),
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

fn collect_jsonl(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl(&path, out);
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
    Some(title.chars().take(80).collect())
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
}
