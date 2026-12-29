//! One-shot Pi JSONL RPC operations used by bridge commands.
//!
//! Pi keeps the native session authoritative. Commands such as `/compact`,
//! `/context`, `/export html` and `/fork` must use Pi's RPC commands rather
//! than forwarding slash text to the model. Each operation starts a short-lived
//! `pi --mode rpc` process bound to the existing native session and closes it
//! after the response is received.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use larkline_contract::ports::agent::{SessionOperation, SessionOperationOutcome};
use larkline_kernel::domain::AgentError;
use larkline_kernel::domain::agent_event::UsageInfo;
use larkline_kernel::domain::error::AgentErrorKind;

use super::SpawnedProcess;
use super::pi::PiNativeConfig;

const RPC_TIMEOUT: Duration = Duration::from_secs(120);

struct PiRpcClient {
    process: SpawnedProcess,
}

impl PiRpcClient {
    fn spawn(
        config: &PiNativeConfig,
        cwd: &Path,
        session_id: Option<&str>,
        model: Option<&str>,
    ) -> Result<Self, AgentError> {
        let args = config.resolved_args(session_id, model);
        let process = SpawnedProcess::spawn(&config.binary, &args, cwd)?;
        Ok(Self { process })
    }

    async fn request(&mut self, command: Value, expected: &str) -> Result<Value, AgentError> {
        self.process.send_value(&command)?;
        let id = command
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string);
        loop {
            let Some(line) = tokio::time::timeout(RPC_TIMEOUT, self.process.next_line())
                .await
                .map_err(|_| {
                    AgentError::with_kind(
                        AgentErrorKind::Timeout,
                        format!("Pi RPC `{expected}` timed out"),
                    )
                })?
            else {
                return Err(AgentError::with_kind(
                    AgentErrorKind::ProcessExited,
                    format!("Pi RPC process exited before `{expected}` response"),
                ));
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if value.get("type").and_then(Value::as_str) != Some("response") {
                continue;
            }
            if let Some(expected_id) = id.as_deref()
                && value.get("id").and_then(Value::as_str) != Some(expected_id)
            {
                continue;
            }
            let response_command = value.get("command").and_then(Value::as_str).unwrap_or("");
            if response_command != expected {
                continue;
            }
            if value.get("success").and_then(Value::as_bool) == Some(true) {
                return Ok(value.get("data").cloned().unwrap_or(Value::Null));
            }
            let error = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Pi RPC command failed");
            return Err(AgentError::new(error.to_string()));
        }
    }

    fn close(mut self) {
        self.process.close_stdin();
    }
}

fn u64_field(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

fn f64_field(value: &Value, key: &str) -> Option<f64> {
    value.get(key).and_then(Value::as_f64)
}

fn usage_from_stats(data: &Value) -> Option<UsageInfo> {
    let tokens = data.get("tokens")?;
    let usage = UsageInfo {
        input_tokens: u64_field(tokens, "input"),
        output_tokens: u64_field(tokens, "output"),
        cached_input_tokens: u64_field(tokens, "cacheRead"),
        reasoning_output_tokens: None,
        cost_usd: f64_field(data, "cost"),
    };
    (usage.input_tokens.is_some() || usage.output_tokens.is_some() || usage.cost_usd.is_some())
        .then_some(usage)
}

/// Execute one Pi RPC operation against a saved native session.
pub(crate) async fn execute(
    config: &PiNativeConfig,
    cwd: &Path,
    session_id: Option<&str>,
    model: Option<&str>,
    operation: SessionOperation,
) -> Result<SessionOperationOutcome, AgentError> {
    match operation {
        SessionOperation::Compact { instructions } => {
            let session_id = session_id.ok_or_else(|| {
                AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "Pi compaction requires an existing native session",
                )
            })?;
            let mut client = PiRpcClient::spawn(config, cwd, Some(session_id), model)?;
            let mut command = json!({"id": "larkline-compact", "type": "compact"});
            if let Some(instructions) = instructions.filter(|value| !value.trim().is_empty()) {
                command["customInstructions"] = Value::String(instructions);
            }
            let data = client.request(command, "compact").await?;
            client.close();
            let before = u64_field(&data, "tokensBefore");
            let after = u64_field(&data, "estimatedTokensAfter");
            let summary = data.get("summary").and_then(Value::as_str).unwrap_or("");
            let message = match (before, after) {
                (Some(before), Some(after)) => {
                    format!("context compacted: {before} -> {after} tokens (estimated)")
                }
                _ => "context compacted".to_string(),
            };
            Ok(SessionOperationOutcome {
                message,
                metadata: json!({
                    "summary": summary,
                    "tokens_before": before,
                    "estimated_tokens_after": after,
                    "usage": data.get("usage").cloned().unwrap_or(Value::Null),
                }),
                ..Default::default()
            })
        }
        SessionOperation::GetStats => {
            let session_id = session_id.ok_or_else(|| {
                AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "Pi session stats require an existing native session",
                )
            })?;
            let mut client = PiRpcClient::spawn(config, cwd, Some(session_id), model)?;
            let data = client
                .request(
                    json!({"id": "larkline-stats", "type": "get_session_stats"}),
                    "get_session_stats",
                )
                .await?;
            client.close();
            let context = data.get("contextUsage");
            let context_used = context.and_then(|value| u64_field(value, "tokens"));
            let context_size = context.and_then(|value| u64_field(value, "contextWindow"));
            Ok(SessionOperationOutcome {
                message: "session stats".to_string(),
                context_used,
                context_size,
                usage: usage_from_stats(&data),
                metadata: data,
                ..Default::default()
            })
        }
        SessionOperation::Fork => {
            let session_id = session_id.ok_or_else(|| {
                AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "Pi fork requires an existing native session",
                )
            })?;
            let mut client = PiRpcClient::spawn(config, cwd, Some(session_id), model)?;
            let clone = client
                .request(json!({"id": "larkline-clone", "type": "clone"}), "clone")
                .await?;
            if clone.get("cancelled").and_then(Value::as_bool) == Some(true) {
                return Err(AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "Pi cancelled the fork",
                ));
            }
            let state = client
                .request(
                    json!({"id": "larkline-state", "type": "get_state"}),
                    "get_state",
                )
                .await?;
            client.close();
            let new_session_id = state
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| {
                    AgentError::with_kind(AgentErrorKind::Protocol, "Pi fork returned no sessionId")
                })?;
            Ok(SessionOperationOutcome {
                message: format!("created Pi forked session `{new_session_id}`"),
                native_session_id: Some(new_session_id),
                metadata: state,
                ..Default::default()
            })
        }
        SessionOperation::ExportHtml => {
            let session_id = session_id.ok_or_else(|| {
                AgentError::with_kind(
                    AgentErrorKind::InvalidState,
                    "Pi HTML export requires an existing native session",
                )
            })?;
            let mut client = PiRpcClient::spawn(config, cwd, Some(session_id), model)?;
            let path = std::env::temp_dir()
                .join(format!("larkline-pi-session-{}.html", uuid::Uuid::new_v4()));
            let data = client
                .request(
                    json!({
                        "id": "larkline-export",
                        "type": "export_html",
                        "outputPath": path.to_string_lossy(),
                    }),
                    "export_html",
                )
                .await?;
            client.close();
            let path = data
                .get("path")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| path.to_string_lossy().into_owned());
            Ok(SessionOperationOutcome {
                message: "exported Pi session HTML".to_string(),
                path: Some(path),
                metadata: data,
                ..Default::default()
            })
        }
        SessionOperation::Undo => Err(AgentError::unsupported(
            "Pi RPC does not provide a verified file undo operation",
        )),
        SessionOperation::Close
        | SessionOperation::SetMode { .. }
        | SessionOperation::ProviderCommand { .. } => Err(AgentError::unsupported(
            "Pi RPC does not support this session operation",
        )),
    }
}

#[cfg(test)]
mod tests;
