//! One-shot ACP protocol operations used by chat commands.
//!
//! These helpers open a bounded ACP connection, resume the existing native
//! session when needed, perform one operation, and always close the child.
//! They are intentionally separate from `AcpDriver` so commands such as
//! `/compact`, `/undo`, `/plan` and `/delete --native` can use the protocol
//! without relying on a live turn.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use larkline_contract::ports::agent::{SessionOperation, SessionOperationOutcome};
use larkline_kernel::domain::{AgentError, ProviderCommandInfo, SessionModeOption};

use crate::acp::protocol::InitializeResponseExt;
use crate::acp::runtime::{AcpLaunchSpec, acp_error_to_agent_error};
use crate::acp_client::{AcpRuntime, AcpServerRequestHandler};

struct CommandRequestHandler;

#[async_trait]
impl AcpServerRequestHandler for CommandRequestHandler {}

async fn open_session(
    runtime: &AcpRuntime,
    session_id: &str,
    cwd: &Path,
) -> Result<Value, AgentError> {
    let initialize = runtime.initialize_response().ok_or_else(|| {
        AgentError::protocol("ACP command operation ran before initialize completed")
    })?;
    if initialize.supports_resume() {
        let response = runtime
            .resume_session_for(session_id.to_string(), cwd.to_path_buf())
            .await
            .map_err(acp_error_to_agent_error)?;
        Ok(serde_json::to_value(&response).unwrap_or(Value::Null))
    } else if initialize.supports_load_session() {
        let response = runtime
            .load_session_for(session_id.to_string(), cwd.to_path_buf())
            .await
            .map_err(acp_error_to_agent_error)?;
        Ok(serde_json::to_value(&response).unwrap_or(Value::Null))
    } else {
        Err(AgentError::unsupported(
            "ACP provider cannot resume or load an existing session for command execution",
        ))
    }
}

fn config_option_id(response: &Value, model: bool) -> String {
    let Some(options) = response
        .get("configOptions")
        .or_else(|| response.get("config_options"))
        .and_then(Value::as_array)
    else {
        return if model { "model" } else { "effort" }.to_string();
    };
    for option in options {
        let id = option.get("id").and_then(Value::as_str).unwrap_or_default();
        let category = option
            .get("category")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let id_lower = id.to_ascii_lowercase();
        let category_lower = category.to_ascii_lowercase();
        let matches = if model {
            id_lower == "model" || category_lower == "model"
        } else {
            id_lower == "effort"
                || id_lower == "thought_level"
                || matches!(
                    category_lower.as_str(),
                    "thought_level" | "reasoning_effort" | "effort"
                )
        };
        if matches {
            return id.to_string();
        }
    }
    if model { "model" } else { "effort" }.to_string()
}

/// Apply model/effort config to an existing ACP native session through a
/// one-shot resume/set_config_option/close connection.
pub(crate) async fn apply_session_config(
    spec: &AcpLaunchSpec,
    cwd: &Path,
    session_id: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<(), AgentError> {
    if model.is_none() && effort.is_none() {
        return Ok(());
    }
    let options = spec.spawn_options(Some(&cwd.to_path_buf()));
    let runtime = AcpRuntime::start(options, Arc::new(CommandRequestHandler))
        .await
        .map_err(acp_error_to_agent_error)?;
    let result = async {
        runtime
            .initialize()
            .await
            .map_err(acp_error_to_agent_error)?;
        let response = open_session(&runtime, session_id, cwd).await?;
        for (value, is_model) in [(model, true), (effort, false)] {
            let Some(value) = value else { continue };
            let config_id = config_option_id(&response, is_model);
            let request = crate::acp::protocol::SetSessionConfigOptionRequest::new(
                crate::acp::protocol::SessionId::new(session_id.to_string()),
                crate::acp::protocol::SessionConfigId::new(config_id),
                crate::acp::protocol::SessionConfigOptionValue::ValueId {
                    value: crate::acp::protocol::SessionConfigValueId::new(value.to_string()),
                },
            );
            runtime
                .set_config_option(request)
                .await
                .map_err(acp_error_to_agent_error)?;
        }
        Ok(())
    }
    .await;
    let _ = runtime.close().await;
    result
}

/// Execute one command-oriented ACP operation against `session_id`.
pub(crate) async fn execute_operation(
    spec: &AcpLaunchSpec,
    cwd: &Path,
    session_id: Option<&str>,
    operation: SessionOperation,
) -> Result<SessionOperationOutcome, AgentError> {
    let options = spec.spawn_options(Some(&cwd.to_path_buf()));
    let runtime = AcpRuntime::start(options, Arc::new(CommandRequestHandler))
        .await
        .map_err(acp_error_to_agent_error)?;
    let result = execute_on_runtime(&runtime, cwd, session_id, operation).await;
    let _ = runtime.close().await;
    result
}

async fn execute_on_runtime(
    runtime: &AcpRuntime,
    cwd: &Path,
    session_id: Option<&str>,
    operation: SessionOperation,
) -> Result<SessionOperationOutcome, AgentError> {
    let initialize = runtime
        .initialize()
        .await
        .map_err(acp_error_to_agent_error)?;
    match operation {
        SessionOperation::ProviderCommand { name, args } => {
            let session_id = session_id.ok_or_else(|| {
                AgentError::with_kind(
                    larkline_kernel::domain::AgentErrorKind::InvalidState,
                    format!("ACP command `/{name}` requires an existing native session"),
                )
            })?;
            open_session(runtime, session_id, cwd).await?;
            let mut text = format!("/{name}");
            if !args.trim().is_empty() {
                text.push(' ');
                text.push_str(args.trim());
            }
            let response = runtime
                .session_prompt_text(session_id.to_string(), text)
                .await
                .map_err(acp_error_to_agent_error)?;
            Ok(SessionOperationOutcome {
                message: format!(
                    "provider command `/{name}` completed ({:?})",
                    response.stop_reason
                ),
                metadata: serde_json::json!({ "stopReason": response.stop_reason }),
                ..Default::default()
            })
        }
        SessionOperation::SetMode { mode } => {
            let session_id = session_id.ok_or_else(|| {
                AgentError::with_kind(
                    larkline_kernel::domain::AgentErrorKind::InvalidState,
                    "ACP mode selection requires an existing native session",
                )
            })?;
            open_session(runtime, session_id, cwd).await?;
            let request = crate::acp::protocol::SetSessionModeRequest::new(
                crate::acp::protocol::SessionId::new(session_id.to_string()),
                crate::acp::protocol::SessionModeId::new(mode.clone()),
            );
            let response = runtime
                .set_mode(request)
                .await
                .map_err(acp_error_to_agent_error)?;
            Ok(SessionOperationOutcome {
                message: format!("session mode set to `{mode}`"),
                metadata: serde_json::to_value(&response).unwrap_or(Value::Null),
                ..Default::default()
            })
        }
        SessionOperation::Close => {
            let session_id = session_id.ok_or_else(|| {
                AgentError::with_kind(
                    larkline_kernel::domain::AgentErrorKind::InvalidState,
                    "ACP close requires a native session id",
                )
            })?;
            if !initialize.supports_close() {
                return Err(AgentError::unsupported(
                    "ACP provider does not advertise session/close",
                ));
            }
            open_session(runtime, session_id, cwd).await?;
            let request = crate::acp::protocol::CloseSessionRequest::new(
                crate::acp::protocol::SessionId::new(session_id.to_string()),
            );
            let response = runtime
                .close_session(request)
                .await
                .map_err(acp_error_to_agent_error)?;
            Ok(SessionOperationOutcome {
                message: format!("closed native session `{session_id}`"),
                metadata: serde_json::to_value(&response).unwrap_or(Value::Null),
                ..Default::default()
            })
        }
        other => Err(AgentError::unsupported(format!(
            "ACP runtime does not execute {other:?} as a one-shot operation"
        ))),
    }
}

/// Probe commands/modes/config from an ACP session without keeping a driver.
///
/// Used by `/commands`, `/skills`, `/plan`, `/approvals` and dynamic model
/// choices after a previous run has ended its short-lived ACP session.
pub(crate) async fn probe_session_details(
    spec: &AcpLaunchSpec,
    cwd: &Path,
    session_id: Option<&str>,
) -> Result<larkline_contract::ports::agent_driver::DriverRuntimeDetails, AgentError> {
    let options = spec.spawn_options(Some(&cwd.to_path_buf()));
    let runtime = AcpRuntime::start(options, Arc::new(CommandRequestHandler))
        .await
        .map_err(acp_error_to_agent_error)?;
    let result = async {
        let initialize = runtime
            .initialize()
            .await
            .map_err(acp_error_to_agent_error)?;
        let mut details = larkline_contract::ports::agent_driver::DriverRuntimeDetails::default();
        let Some(session_id) = session_id else {
            return Ok(details);
        };
        let mut updates = runtime.subscribe_session_updates();
        let response_value = if initialize.supports_resume() {
            let response = runtime
                .resume_session_for(session_id.to_string(), cwd.to_path_buf())
                .await
                .map_err(acp_error_to_agent_error)?;
            serde_json::to_value(&response).unwrap_or(Value::Null)
        } else if initialize.supports_load_session() {
            let response = runtime
                .load_session_for(session_id.to_string(), cwd.to_path_buf())
                .await
                .map_err(acp_error_to_agent_error)?;
            serde_json::to_value(&response).unwrap_or(Value::Null)
        } else {
            return Ok(details);
        };
        extract_modes(&response_value, &mut details.modes);
        details.config_options = extract_config_options(&response_value);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            match tokio::time::timeout(deadline - now, updates.recv()).await {
                Ok(Some(raw)) => apply_probe_update(&raw, &mut details),
                _ => break,
            }
        }
        Ok(details)
    }
    .await;
    let _ = runtime.close().await;
    result
}

fn extract_config_options(value: &Value) -> Vec<larkline_kernel::domain::ConfigOption> {
    let Some(items) = value
        .get("configOptions")
        .or_else(|| value.get("config_options"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.to_string();
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(id.as_str())
                .to_string();
            let current = item
                .get("currentValue")
                .or_else(|| item.get("current_value"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let choices = item
                .get("options")
                .and_then(Value::as_array)
                .map(|options| {
                    options
                        .iter()
                        .filter_map(|choice| {
                            let id = choice.get("value").and_then(Value::as_str)?.to_string();
                            let name = choice
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or(id.as_str())
                                .to_string();
                            Some(larkline_kernel::domain::ConfigOptionChoice {
                                id,
                                name,
                                description: choice
                                    .get("description")
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(larkline_kernel::domain::ConfigOption {
                id,
                name,
                current,
                choices,
            })
        })
        .collect()
}

fn update_object(value: &Value) -> Option<&Value> {
    value
        .get("params")
        .and_then(|params| params.get("update").or(Some(params)))
        .or_else(|| value.get("update"))
        .or(Some(value))
}

fn apply_probe_update(
    raw: &Value,
    details: &mut larkline_contract::ports::agent_driver::DriverRuntimeDetails,
) {
    let Some(obj) = update_object(raw) else {
        return;
    };
    let kind = obj.get("sessionUpdate").and_then(Value::as_str);
    if kind == Some("config_option_update")
        || obj.get("configOptions").is_some()
        || obj.get("config_options").is_some()
    {
        let options = extract_config_options(obj);
        if !options.is_empty() || kind == Some("config_option_update") {
            details.config_options = options;
        }
    }
    if kind == Some("current_mode_update")
        && let Some(mode) = obj
            .get("currentModeId")
            .or_else(|| obj.get("current_mode_id"))
            .and_then(Value::as_str)
    {
        details.modes.current = Some(mode.to_string());
    }
    if kind == Some("available_commands_update")
        || obj.get("availableCommands").is_some()
        || obj.get("available_commands").is_some()
    {
        if !details.available_commands.is_empty() {
            details.available_commands.clear();
        }
        extract_commands(obj, &mut details.available_commands);
    }
}

fn extract_modes(value: &Value, modes: &mut larkline_kernel::domain::SessionModeSnapshot) {
    let raw = value.get("modes").unwrap_or(value);
    if let Some(current) = raw
        .get("currentModeId")
        .or_else(|| raw.get("current_mode_id"))
        .and_then(Value::as_str)
    {
        modes.current = Some(current.to_string());
    }
    if let Some(items) = raw
        .get("availableModes")
        .or_else(|| raw.get("available_modes"))
        .and_then(Value::as_array)
    {
        let mut available: Vec<SessionModeOption> = items
            .iter()
            .filter_map(|item| {
                let id = item.get("id").and_then(Value::as_str)?.to_string();
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(id.as_str())
                    .to_string();
                let description = item
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Some(SessionModeOption {
                    id,
                    name,
                    description,
                })
            })
            .collect();
        if !available.is_empty() {
            modes.available = std::mem::take(&mut available);
        }
    }
}

fn extract_commands(value: &Value, commands: &mut Vec<ProviderCommandInfo>) {
    use larkline_kernel::domain::ProviderCommandKind;
    let update = value
        .get("params")
        .and_then(|params| params.get("update").or(Some(params)));
    let obj = update.unwrap_or(value);
    let Some(items) = obj
        .get("availableCommands")
        .or_else(|| obj.get("available_commands"))
        .and_then(Value::as_array)
    else {
        return;
    };
    let parsed: Vec<ProviderCommandInfo> = items
        .iter()
        .filter_map(|item| {
            let name = item.get("name").and_then(Value::as_str)?.to_string();
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let input_hint = item
                .get("input")
                .and_then(|input| {
                    input
                        .get("hint")
                        .and_then(Value::as_str)
                        .or_else(|| input.as_str())
                })
                .map(str::to_string);
            let kind_value = item
                .get("_meta")
                .and_then(|meta| meta.get("kind"))
                .or_else(|| item.get("kind"))
                .and_then(Value::as_str);
            let kind = if kind_value.is_some_and(|kind| kind.eq_ignore_ascii_case("skill")) {
                ProviderCommandKind::Skill
            } else {
                ProviderCommandKind::Command
            };
            Some(ProviderCommandInfo {
                name,
                description,
                input_hint,
                kind,
            })
        })
        .collect();
    if !parsed.is_empty() || items.is_empty() {
        *commands = parsed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn probe_update_parses_config_options_modes_and_commands() {
        let mut details = larkline_contract::ports::agent_driver::DriverRuntimeDetails::default();
        let response = json!({
            "configOptions": [{
                "id": "model",
                "name": "Model",
                "category": "model",
                "currentValue": "m2",
                "options": [
                    { "value": "m1", "name": "Model 1" },
                    { "value": "m2", "name": "Model 2" }
                ]
            }]
        });
        details.config_options = extract_config_options(&response);
        assert_eq!(details.config_options.len(), 1);
        assert_eq!(config_option_id(&response, true), "model");
        apply_probe_update(
            &json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s1",
                    "update": {
                        "sessionUpdate": "available_commands_update",
                        "availableCommands": [
                            { "name": "compact", "description": "Compact" },
                            { "name": "review", "description": "Review", "_meta": { "kind": "skill" } }
                        ]
                    }
                }
            }),
            &mut details,
        );
        assert_eq!(details.available_commands.len(), 2);
        assert_eq!(
            details.available_commands[1].kind,
            larkline_kernel::domain::ProviderCommandKind::Skill
        );
        apply_probe_update(
            &json!({
                "params": {
                    "sessionId": "s1",
                    "update": {
                        "sessionUpdate": "config_option_update",
                        "configOptions": [{
                            "id": "effort",
                            "name": "Effort",
                            "category": "effort",
                            "currentValue": "high",
                            "options": [{ "value": "high", "name": "High" }]
                        }]
                    }
                }
            }),
            &mut details,
        );
        assert_eq!(details.config_options[0].id, "effort");
        apply_probe_update(
            &json!({
                "params": {
                    "sessionId": "s1",
                    "update": { "sessionUpdate": "current_mode_update", "currentModeId": "plan" }
                }
            }),
            &mut details,
        );
        assert_eq!(details.modes.current.as_deref(), Some("plan"));
    }
}
