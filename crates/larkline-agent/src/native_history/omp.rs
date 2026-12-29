//! Oh My Pi (OMP) session history reader.

use std::path::Path;

use larkline_contract::ports::agent::AgentSessionSummary;

use super::{
    JsonlSessionFormat, list_jsonl_sessions, session_header_cwd, session_header_id, string_at,
    user_message_title,
};

pub fn list_omp_sessions(home: &Path, cwd: &Path) -> Vec<AgentSessionSummary> {
    let root = home.join(".omp").join("agent").join("sessions");
    list_jsonl_sessions(JsonlSessionFormat {
        root: &root,
        cwd,
        source: "native:omp",
        session_id: session_header_id,
        cwd_of: session_header_cwd,
        title_of: |value| {
            if value.get("type").and_then(|value| value.as_str()) == Some("title") {
                return string_at(value, "/title");
            }
            user_message_title(value)
        },
        skip: |_| false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_history::write_test_file;

    #[test]
    fn lists_omp_sessions_for_matching_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let cwd = home.join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd_str = cwd.to_string_lossy();
        write_test_file(
            &home.join(".omp/agent/sessions/-repo/session-one.jsonl"),
            &format!(
                "{}\n{}\n{}\n",
                serde_json::json!({"type":"title","v":1,"title":"OMP title"}),
                serde_json::json!({"type":"session","version":3,"id":"omp-1","cwd":cwd_str}),
                serde_json::json!({"type":"model_change","model":"opencode-go/deepseek-v4.1-flash"}),
            ),
        );
        write_test_file(
            &home.join(".omp/agent/sessions/-other/session-two.jsonl"),
            &format!(
                "{}\n",
                serde_json::json!({"type":"session","version":3,"id":"omp-2","cwd":"/other"}),
            ),
        );
        let sessions = list_omp_sessions(home, &cwd);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "omp-1");
        assert_eq!(sessions[0].title.as_deref(), Some("OMP title"));
        assert_eq!(sessions[0].source.as_deref(), Some("native:omp"));
    }

    #[test]
    fn falls_back_to_first_user_message_when_title_record_is_empty() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let cwd = home.join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd_str = cwd.to_string_lossy();
        write_test_file(
            &home.join(".omp/agent/sessions/-repo/session-one.jsonl"),
            &format!(
                "{}\n{}\n{}\n",
                serde_json::json!({"type":"title","v":1,"title":""}),
                serde_json::json!({"type":"session","version":3,"id":"omp-1","cwd":cwd_str}),
                serde_json::json!({"type":"message","message":{"role":"user","content":[{"type":"text","text":"untitled prompt"}]}}),
            ),
        );
        let sessions = list_omp_sessions(home, &cwd);
        assert_eq!(sessions[0].title.as_deref(), Some("untitled prompt"));
    }
}
