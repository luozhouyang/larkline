//! Codex CLI session history reader.

use std::path::Path;

use larkline_contract::ports::agent::AgentSessionSummary;

use super::{JsonlSessionFormat, extract_title, list_jsonl_sessions};

pub fn list_codex_sessions(home: &Path, cwd: &Path) -> Vec<AgentSessionSummary> {
    let root = home.join(".codex").join("sessions");
    list_jsonl_sessions(JsonlSessionFormat {
        root: &root,
        cwd,
        source: "native:codex",
        session_id: |value| {
            value
                .pointer("/payload/session_id")
                .and_then(|value| value.as_str())
                .or_else(|| {
                    value
                        .pointer("/payload/id")
                        .and_then(|value| value.as_str())
                })
                .map(str::to_string)
        },
        cwd_of: |value| {
            value
                .pointer("/payload/cwd")
                .and_then(|value| value.as_str())
                .map(str::to_string)
        },
        title_of: |value| {
            let payload_type = value
                .pointer("/payload/type")
                .and_then(|value| value.as_str());
            if payload_type == Some("message")
                && value
                    .pointer("/payload/role")
                    .and_then(|value| value.as_str())
                    == Some("user")
            {
                return extract_title(value.pointer("/payload/content"));
            }
            if payload_type == Some("user_message") {
                return extract_title(value.pointer("/payload/message"));
            }
            None
        },
        skip: |_| false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_history::write_test_file;

    #[test]
    fn lists_codex_sessions_for_matching_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let cwd = home.join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd_str = cwd.to_string_lossy();
        write_test_file(
            &home.join(".codex/sessions/2026/01/01/rollout-one.jsonl"),
            &format!(
                "{}\n{}\n",
                serde_json::json!({"type":"session_meta","payload":{"id":"codex-1","cwd":cwd_str}}),
                serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"add a test"}]}}),
            ),
        );
        write_test_file(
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
