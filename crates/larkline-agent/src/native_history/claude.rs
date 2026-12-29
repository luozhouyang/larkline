//! Claude Code session history reader.

use std::path::Path;

use larkline_contract::ports::agent::AgentSessionSummary;

use super::{JsonlSessionFormat, extract_title, list_jsonl_sessions, string_at};

pub fn list_claude_sessions(home: &Path, cwd: &Path) -> Vec<AgentSessionSummary> {
    let root = home.join(".claude").join("projects");
    list_jsonl_sessions(JsonlSessionFormat {
        root: &root,
        cwd,
        source: "native:claude",
        session_id: |value| {
            string_at(value, "/sessionId").or_else(|| string_at(value, "/session_id"))
        },
        cwd_of: |value| string_at(value, "/cwd"),
        title_of: |value| {
            if string_at(value, "/type").as_deref() != Some("user") {
                return None;
            }
            extract_title(value.pointer("/message/content"))
        },
        skip: |value| value.get("isSidechain").and_then(|value| value.as_bool()) == Some(true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_history::write_test_file;

    #[test]
    fn lists_claude_sessions_for_matching_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let cwd = home.join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd_str = cwd.to_string_lossy();
        write_test_file(
            &home.join(".claude/projects/proj/session-1.jsonl"),
            &format!(
                "{}\n{}\n",
                serde_json::json!({"type":"system","sessionId":"claude-1"}),
                serde_json::json!({"type":"user","cwd":cwd_str,"message":{"content":"fix the login bug"}}),
            ),
        );
        write_test_file(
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
    fn skips_sidechains_and_masks_titles() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let cwd = home.join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd_str = cwd.to_string_lossy();
        write_test_file(
            &home.join(".claude/projects/proj/sidechain.jsonl"),
            &format!(
                "{}\n{}\n",
                serde_json::json!({"type":"user","isSidechain":true,"sessionId":"side","cwd":cwd_str}),
                serde_json::json!({"type":"user","isSidechain":true,"cwd":cwd_str,"message":{"content":"side task"}}),
            ),
        );
        let long = format!("fix login for user test@example.com {}", "x".repeat(120));
        write_test_file(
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
