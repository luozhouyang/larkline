//! Pi Coding Agent session history reader.

use std::path::Path;

use larkline_contract::ports::agent::AgentSessionSummary;

use super::{
    JsonlSessionFormat, list_jsonl_sessions, session_header_cwd, session_header_id,
    user_message_title,
};

pub fn list_pi_sessions(home: &Path, cwd: &Path) -> Vec<AgentSessionSummary> {
    let root = home.join(".pi").join("agent").join("sessions");
    list_jsonl_sessions(JsonlSessionFormat {
        root: &root,
        cwd,
        source: "native:pi",
        session_id: session_header_id,
        cwd_of: session_header_cwd,
        title_of: user_message_title,
        skip: |_| false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_history::write_test_file;

    #[test]
    fn lists_pi_sessions_for_matching_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let cwd = home.join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd_str = cwd.to_string_lossy();
        write_test_file(
            &home.join(".pi/agent/sessions/--repo--/session-one.jsonl"),
            &format!(
                "{}\n{}\n{}\n",
                serde_json::json!({"type":"session","version":3,"id":"pi-1","cwd":cwd_str}),
                serde_json::json!({"type":"model_change","provider":"openai","modelId":"gpt"}),
                serde_json::json!({"type":"message","message":{"role":"user","content":[{"type":"text","text":"fix pi history"}]}}),
            ),
        );
        write_test_file(
            &home.join(".pi/agent/sessions/--other--/session-two.jsonl"),
            &format!(
                "{}\n",
                serde_json::json!({"type":"session","version":3,"id":"pi-2","cwd":"/other"}),
            ),
        );
        let sessions = list_pi_sessions(home, &cwd);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "pi-1");
        assert_eq!(sessions[0].title.as_deref(), Some("fix pi history"));
        assert_eq!(sessions[0].source.as_deref(), Some("native:pi"));
    }
}
