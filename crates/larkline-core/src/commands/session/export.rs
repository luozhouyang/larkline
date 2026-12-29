use super::*;
use larkline_contract::ports::agent::SessionOperation;
use larkline_kernel::domain::SessionId;
use larkline_kernel::domain::agent_event::AgentEvent;
fn render_event(event: &AgentEvent) -> Option<String> {
    match event {
        AgentEvent::TextDelta { text, .. } if !text.trim().is_empty() => Some(text.clone()),
        AgentEvent::ThinkingDelta { text, .. } if !text.trim().is_empty() => {
            Some(format!("> [thinking] {text}"))
        }
        AgentEvent::ToolStarted { tool } => Some(format!(
            "- tool: {} ({})",
            tool.name,
            tool.title.as_deref().unwrap_or(&tool.tool_call_id)
        )),
        AgentEvent::ToolCompleted {
            tool_call_id,
            result,
        } => {
            let output = result
                .content
                .iter()
                .filter_map(|block| match block {
                    larkline_kernel::domain::agent_event::ContentBlock::Text { text } => {
                        Some(text.clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let status = if result.is_error { "error" } else { "done" };
            Some(format!(
                "- tool result {tool_call_id} [{status}]{}",
                if output.trim().is_empty() {
                    String::new()
                } else {
                    format!(": {}", output.chars().take(500).collect::<String>())
                }
            ))
        }
        AgentEvent::TurnFailed { error } => Some(format!("- turn failed: {}", error.message)),
        AgentEvent::Notice { message } => Some(format!("- notice: {message}")),
        _ => None,
    }
}
pub(crate) async fn handle_export(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let format = args.trim().to_ascii_lowercase();
    let format = if format.is_empty() || format == "md" || format == "markdown" {
        "markdown"
    } else if format == "json" {
        "json"
    } else if format == "html" {
        "html"
    } else {
        return CommandOutcome::reply("用法：`/export [markdown|json|html]`");
    };
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd_text = effective.cwd.to_string_lossy().to_string();

    if format == "html" {
        let session_id = bridge
            .sessions
            .raw(&scope)
            .await
            .ok()
            .flatten()
            .and_then(|entry| {
                entry
                    .resume_for_agent(effective.agent, &cwd_text)
                    .map(str::to_string)
            });
        let Some(session_id) = session_id else {
            return CommandOutcome::reply("当前会话没有 provider session，无法导出 HTML。");
        };
        return match bridge
            .agent_registry()
            .session_operation(
                effective.agent,
                effective.cwd.as_path(),
                Some(&session_id),
                effective.model.as_deref(),
                SessionOperation::ExportHtml,
            )
            .await
        {
            Ok(outcome) => {
                let Some(path) = outcome.path.as_deref() else {
                    return CommandOutcome::reply("provider 导出完成，但没有返回文件路径。");
                };
                match tokio::fs::read(path).await {
                    Ok(bytes) => {
                        let filename = std::path::Path::new(path)
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or("larkline-session.html")
                            .to_string();
                        match bridge
                            .transport
                            .send_file(&message.chat_id.0, filename, bytes)
                            .await
                        {
                            Ok(_) => {
                                CommandOutcome::reply(format!("✅ 已导出 HTML 会话：`{}`", path))
                            }
                            Err(error) => CommandOutcome::reply(format!(
                                "HTML 已生成于 `{path}`，但发送文件失败：{error}"
                            )),
                        }
                    }
                    Err(error) => {
                        CommandOutcome::reply(format!("无法读取导出文件 `{path}`：{error}"))
                    }
                }
            }
            Err(error) => unsupported_export(effective.agent.display_name(), error),
        };
    }

    let session_id = SessionId::new(format!("session:{scope}"));
    let turns = bridge
        .durable
        .turns
        .list_by_session(&session_id)
        .await
        .unwrap_or_default();
    let events = bridge
        .durable
        .events
        .list_by_session(&session_id)
        .await
        .unwrap_or_default();
    if turns.is_empty() && events.is_empty() {
        return CommandOutcome::reply("当前 scope 没有可导出的持久化会话事件。");
    }
    let body = if format == "json" {
        serde_json::to_string_pretty(&serde_json::json!({
            "profile": bridge.profile_name,
            "scope": scope,
            "agent": effective.agent.binary_name(),
            "cwd": effective.cwd,
            "model": effective.model,
            "effort": effective.effort,
            "turns": turns,
            "events": events,
        }))
        .unwrap_or_else(|error| format!("{{\"error\":\"{error}\"}}"))
    } else {
        let mut out = vec![
            "# Larkline Session Export".to_string(),
            String::new(),
            format!("- profile: `{}`", bridge.profile_name),
            format!("- scope: `{scope}`"),
            format!("- agent: `{}`", effective.agent.binary_name()),
            format!("- cwd: `{}`", effective.cwd.display()),
            format!(
                "- model: `{}`",
                effective.model.as_deref().unwrap_or("default")
            ),
            format!(
                "- effort: `{}`",
                effective.effort.as_deref().unwrap_or("default")
            ),
            format!("- turns: {}", turns.len()),
            format!("- events: {}", events.len()),
            String::new(),
            "## Turns".to_string(),
        ];
        for turn in &turns {
            out.push(format!(
                "- `{}` · {:?} · {}",
                turn.id, turn.status, turn.idempotency_key
            ));
        }
        out.push(String::new());
        out.push("## Conversation".to_string());
        for stored in &events {
            if let Some(line) = render_event(&stored.envelope.event) {
                out.push(line);
            }
        }
        out.join("\n")
    };
    if body.chars().count() > 3500 {
        let filename = if format == "json" {
            "larkline-session.json"
        } else {
            "larkline-session.md"
        };
        match bridge
            .transport
            .send_file(
                &message.chat_id.0,
                filename.to_string(),
                body.clone().into_bytes(),
            )
            .await
        {
            Ok(_) => CommandOutcome::reply(format!(
                "✅ 会话导出已生成并作为 `{filename}` 发送（{} bytes）。",
                body.len()
            )),
            Err(error) => CommandOutcome::reply(format!(
                "导出内容较长且文件发送失败：{error}\n\n{}",
                body.chars().take(3000).collect::<String>()
            )),
        }
    } else {
        CommandOutcome::reply(body)
    }
}
fn unsupported_export(agent: &str, error: larkline_kernel::domain::AgentError) -> CommandOutcome {
    if error.kind == Some(larkline_kernel::domain::AgentErrorKind::Unsupported)
        || error.message.to_ascii_lowercase().contains("unsupported")
    {
        CommandOutcome::reply(format!(
            "⚠️ {agent} 当前 transport 不支持 bridge 侧 HTML 导出；可改用 `/export markdown` 或 `/export json`。"
        ))
    } else {
        CommandOutcome::reply(format!("导出失败：{}", error.message))
    }
}
