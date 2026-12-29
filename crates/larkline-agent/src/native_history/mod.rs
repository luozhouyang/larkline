//! Local native-session history readers for `/resume` listing.
//!
//! Each provider persists transcripts in its own store. These readers extract
//! only the small metadata needed by the session catalog (id, cwd, title,
//! mtime); they never return transcript text. All listings are filtered to the
//! requested working directory so `/resume` only shows sessions that belong to
//! the current agent/cwd.

mod claude;
mod codex;
mod omp;
mod opencode;
mod pi;

pub use claude::list_claude_sessions;
pub use codex::list_codex_sessions;
pub use omp::list_omp_sessions;
pub use opencode::list_opencode_sessions;
pub use pi::list_pi_sessions;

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

pub(crate) struct JsonlSessionFormat<'a> {
    pub(crate) root: &'a Path,
    pub(crate) cwd: &'a Path,
    pub(crate) source: &'a str,
    pub(crate) session_id: fn(&Value) -> Option<String>,
    pub(crate) cwd_of: fn(&Value) -> Option<String>,
    pub(crate) title_of: fn(&Value) -> Option<String>,
    pub(crate) skip: fn(&Value) -> bool,
}

pub(crate) fn list_jsonl_sessions(format: JsonlSessionFormat<'_>) -> Vec<AgentSessionSummary> {
    let target = normalize_path(format.cwd);
    let mut files = Vec::new();
    collect_jsonl(format.root, 0, &mut files);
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
                let parsed = read_metadata(&path, &format).map(|(id, cwd, title)| CachedMeta {
                    id,
                    cwd,
                    title,
                });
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
            source: Some(format.source.to_string()),
        });
        if sessions.len() >= MAX_SESSIONS {
            break;
        }
    }
    sessions
}

pub(crate) fn session_header_id(value: &Value) -> Option<String> {
    if value.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    string_at(value, "/id")
}

pub(crate) fn session_header_cwd(value: &Value) -> Option<String> {
    if value.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    string_at(value, "/cwd")
}

pub(crate) fn user_message_title(value: &Value) -> Option<String> {
    if value.get("type").and_then(Value::as_str) != Some("message")
        || value.pointer("/message/role").and_then(Value::as_str) != Some("user")
    {
        return None;
    }
    extract_title(value.pointer("/message/content"))
}

fn read_metadata(
    path: &Path,
    format: &JsonlSessionFormat<'_>,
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
        if (format.skip)(&value) {
            return None;
        }
        if id.is_none() {
            id = (format.session_id)(&value);
        }
        if cwd.is_none() {
            cwd = (format.cwd_of)(&value);
        }
        if title.is_none() {
            title = (format.title_of)(&value);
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

pub(crate) fn normalize_path(path: &Path) -> PathBuf {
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

pub(crate) fn string_at(value: &Value, pointer: &str) -> Option<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
}

pub(crate) fn extract_title(value: Option<&Value>) -> Option<String> {
    let value = value?;
    let raw = match value {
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
    let text = bridge_user_text(&raw);
    let title = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() {
        return None;
    }
    let masked = larkline_kernel::domain::text::mask_emails(&title);
    Some(masked.chars().take(80).collect())
}

fn bridge_user_text(raw: &str) -> String {
    if let Some(start) = raw.find("<user_input>") {
        let inner_start = start + "<user_input>".len();
        if let Some(end) = raw[inner_start..].find("</user_input>") {
            let inner = raw[inner_start..inner_start + end].trim();
            if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(inner)
                && let Some(text) = object.get("text").and_then(Value::as_str)
            {
                return text.to_string();
            }
            return inner.to_string();
        }
    }
    let mut text = raw.to_string();
    for tag in ["bridge_context", "system-reminder"] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        while let Some(start) = text.find(&open) {
            let Some(relative_end) = text[start..].find(&close) else {
                break;
            };
            let end = start + relative_end + close.len();
            text.replace_range(start..end, "");
        }
    }
    text
}

#[cfg(test)]
pub(crate) fn write_test_file(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_user_input_text_from_bridge_wrapped_prompt() {
        let wrapped = "<bridge_context>\n{\"chatId\":\"oc_1\"}\n</bridge_context>\n\n<user_input>\n{\"text\":\"@bot fix the login bug\"}\n</user_input>";
        assert_eq!(
            extract_title(Some(&Value::String(wrapped.to_string()))).as_deref(),
            Some("@bot fix the login bug")
        );
    }

    #[test]
    fn strips_bridge_and_reminder_blocks_from_plain_title() {
        let wrapped = "<system-reminder>Today: 2026-12-29</system-reminder>\n\n<bridge_context>\n{}\n</bridge_context>\n\nfix tests";
        assert_eq!(
            extract_title(Some(&Value::String(wrapped.to_string()))).as_deref(),
            Some("fix tests")
        );
    }
}
