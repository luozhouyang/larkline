//! OpenCode session history reader backed by `opencode session list`.
//!
//! OpenCode stores sessions in its own service database; the supported way to
//! enumerate them is the CLI JSON surface. The command is scoped to the cwd
//! (current project), and we re-check the returned `directory` so stale or
//! symlinked project entries cannot leak into another workspace's `/resume`.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use larkline_contract::ports::agent::{AgentError, AgentSessionSummary};
use larkline_kernel::domain::AgentErrorKind;
use serde_json::Value;

use super::{extract_title, normalize_path};

const OPENCODE_LIST_TIMEOUT: Duration = Duration::from_secs(20);
const OPENCODE_LIST_LIMIT: &str = "100";

pub async fn list_opencode_sessions(
    binary: &Path,
    cwd: &Path,
) -> Result<Vec<AgentSessionSummary>, AgentError> {
    let output = tokio::time::timeout(
        OPENCODE_LIST_TIMEOUT,
        tokio::process::Command::new(binary)
            .args([
                "session",
                "list",
                "--format",
                "json",
                "--max-count",
                OPENCODE_LIST_LIMIT,
            ])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| {
        AgentError::with_kind(
            AgentErrorKind::RequestTimeout,
            format!(
                "opencode session list timed out after {}s",
                OPENCODE_LIST_TIMEOUT.as_secs()
            ),
        )
    })?
    .map_err(|error| {
        AgentError::spawn_failed(format!("failed to run opencode session list: {error}"))
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(AgentError::new(format!(
            "opencode session list exited with {}{}",
            output.status,
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_opencode_sessions(&stdout, cwd)
}

fn parse_opencode_sessions(
    stdout: &str,
    cwd: &Path,
) -> Result<Vec<AgentSessionSummary>, AgentError> {
    let value: Value = serde_json::from_str(stdout).map_err(|error| {
        AgentError::with_kind(
            AgentErrorKind::ProtocolParse,
            format!("opencode session list returned invalid JSON: {error}"),
        )
    })?;
    let items = value.as_array().ok_or_else(|| {
        AgentError::with_kind(
            AgentErrorKind::ProtocolParse,
            "opencode session list JSON was not an array",
        )
    })?;
    let target = normalize_path(cwd);
    let mut sessions = Vec::new();
    for item in items {
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
        else {
            continue;
        };
        let directory = item.get("directory").and_then(Value::as_str);
        if directory.is_none_or(|directory| normalize_path(Path::new(directory)) != target) {
            continue;
        }
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .and_then(|title| extract_title(Some(&Value::String(title.to_string()))));
        let updated_at = item.get("updated").and_then(Value::as_i64);
        sessions.push(AgentSessionSummary {
            id: id.to_string(),
            title,
            updated_at,
            source: Some("native:opencode".to_string()),
        });
    }
    Ok(sessions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_opencode_sessions_for_matching_cwd_and_masks_title() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let other = temp.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let json = serde_json::json!([
            {
                "id": "ses_one",
                "title": "fix test@example.com login",
                "updated": 1_700_000_000_123_i64,
                "directory": cwd.to_string_lossy(),
            },
            {
                "id": "ses_other",
                "title": "other project",
                "updated": 1_700_000_001_000_i64,
                "directory": other.to_string_lossy(),
            },
        ]);
        let sessions = parse_opencode_sessions(&json.to_string(), &cwd).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "ses_one");
        assert_eq!(sessions[0].source.as_deref(), Some("native:opencode"));
        assert_eq!(sessions[0].updated_at, Some(1_700_000_000_123));
        let title = sessions[0].title.as_deref().unwrap_or_default();
        assert!(!title.contains("test@example.com"), "{title}");
    }

    #[test]
    fn rejects_invalid_opencode_json() {
        let temp = tempfile::tempdir().unwrap();
        let error = parse_opencode_sessions("not json", temp.path()).unwrap_err();
        assert_eq!(error.kind, Some(AgentErrorKind::ProtocolParse));
    }
}
