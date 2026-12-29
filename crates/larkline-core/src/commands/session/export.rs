use super::*;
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

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn sanitize_filename(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let basename = std::path::Path::new(trimmed)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(trimmed);
    let cleaned: String = basename
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '/' | '\\' | '\0') {
                '_'
            } else {
                ch
            }
        })
        .take(120)
        .collect();
    (!cleaned.trim().is_empty()).then_some(cleaned)
}

pub(crate) async fn handle_export(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let mut words = args.split_whitespace();
    let format_token = words.next().unwrap_or("").to_ascii_lowercase();
    let format = match format_token.as_str() {
        "" | "md" | "markdown" => "markdown",
        "json" => "json",
        "html" => "html",
        _ => return CommandOutcome::reply(locale.t("commands.session.export.usage", &[])),
    };
    let filename_arg = words.next();
    if words.next().is_some() {
        return CommandOutcome::reply(locale.t("commands.session.export.usage", &[]));
    }
    let requested_filename = filename_arg.and_then(sanitize_filename);
    let effective = bridge.resolve_effective_settings(&scope, false).await;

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
        return CommandOutcome::reply(locale.t("commands.session.export.no_events", &[]));
    }
    let body = match format {
        "json" => serde_json::to_string_pretty(&serde_json::json!({
            "profile": bridge.profile_name,
            "scope": scope,
            "agent": effective.agent.as_str(),
            "cwd": effective.cwd,
            "model": effective.model,
            "effort": effective.effort,
            "turns": turns,
            "events": events,
        }))
        .unwrap_or_else(|error| format!("{{\"error\":\"{error}\"}}")),
        "html" => {
            let mut out = format!(
                "<!doctype html><html><head><meta charset=\"utf-8\"><title>{}</title></head><body>",
                escape_html(&format!("Larkline Session Export · {scope}"))
            );
            out.push_str(&format!(
                "<h1>Larkline Session Export</h1><ul><li>profile: {}</li><li>scope: {}</li><li>agent: {}</li><li>cwd: {}</li><li>model: {}</li><li>effort: {}</li><li>turns: {}</li><li>events: {}</li></ul><h2>Turns</h2><ul>",
                escape_html(&bridge.profile_name),
                escape_html(&scope),
                escape_html(effective.agent.as_str()),
                escape_html(&effective.cwd.display().to_string()),
                escape_html(effective.model.as_deref().unwrap_or("default")),
                escape_html(effective.effort.as_deref().unwrap_or("default")),
                turns.len(),
                events.len()
            ));
            for turn in &turns {
                out.push_str(&format!(
                    "<li><code>{}</code> · {:?} · {}</li>",
                    escape_html(turn.id.as_str()),
                    turn.status,
                    escape_html(&turn.idempotency_key)
                ));
            }
            out.push_str("</ul><h2>Conversation</h2><pre>");
            for stored in &events {
                if let Some(line) = render_event(&stored.envelope.event) {
                    out.push_str(&escape_html(&line));
                    out.push('\n');
                }
            }
            out.push_str("</pre></body></html>");
            out
        }
        _ => {
            let mut out = vec![
                "# Larkline Session Export".to_string(),
                String::new(),
                format!("- profile: `{}`", bridge.profile_name),
                format!("- scope: `{scope}`"),
                format!("- agent: `{}`", effective.agent.as_str()),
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
        }
    };
    let default_filename = match format {
        "json" => "larkline-session.json",
        "html" => "larkline-session.html",
        _ => "larkline-session.md",
    };
    let send_as_file = requested_filename.is_some() || body.chars().count() > 3500;
    if send_as_file {
        let filename = requested_filename.unwrap_or_else(|| default_filename.to_string());
        match bridge
            .transport
            .send_file(
                &message.chat_id.0,
                filename.clone(),
                body.clone().into_bytes(),
            )
            .await
        {
            Ok(_) => CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.session.export.file_sent",
                filename = filename,
                bytes = body.len()
            )),
            Err(error) => CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.session.export.send_failed_fallback",
                error = error,
                body = body.chars().take(3000).collect::<String>()
            )),
        }
    } else {
        CommandOutcome::reply(body)
    }
}
