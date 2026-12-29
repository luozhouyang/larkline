use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::process::Command as TokioCommand;

use super::truncate_output;
use super::*;
use larkline_contract::presentation::cards::{PanelCardButton, PanelCardInput};

pub(crate) async fn detect_tool_command(kind: &str, cwd: &Path) -> Option<(String, Vec<String>)> {
    if cwd.join("Cargo.toml").exists() {
        return Some(match kind {
            "test" => ("cargo".to_string(), vec!["test".to_string()]),
            "build" => ("cargo".to_string(), vec!["build".to_string()]),
            "lint" => (
                "cargo".to_string(),
                vec!["clippy".to_string(), "--all-targets".to_string()],
            ),
            _ => return None,
        });
    }
    let package_path = cwd.join("package.json");
    if package_path.exists() {
        let package = tokio::fs::read_to_string(&package_path)
            .await
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
        let scripts = package
            .as_ref()
            .and_then(|value| value.get("scripts"))
            .and_then(|value| value.as_object());
        let has_script = |name: &str| {
            scripts
                .map(|scripts| scripts.contains_key(name))
                .unwrap_or(false)
        };
        let script = match kind {
            "test" => "test",
            "build" => "build",
            "lint" => "lint",
            _ => return None,
        };
        if has_script(script) {
            return Some((
                "npm".to_string(),
                vec!["run".to_string(), script.to_string()],
            ));
        }
        if kind == "test" {
            return Some(("npm".to_string(), vec!["test".to_string()]));
        }
    }
    if cwd.join("pyproject.toml").exists() {
        return Some(match kind {
            "test" => ("pytest".to_string(), Vec::new()),
            "build" => (
                "python3".to_string(),
                vec!["-m".to_string(), "build".to_string()],
            ),
            "lint" => ("ruff".to_string(), vec!["check".to_string()]),
            _ => return None,
        });
    }
    if cwd.join("go.mod").exists() {
        return Some(match kind {
            "test" => (
                "go".to_string(),
                vec!["test".to_string(), "./...".to_string()],
            ),
            "build" => (
                "go".to_string(),
                vec!["build".to_string(), "./...".to_string()],
            ),
            "lint" => (
                "go".to_string(),
                vec!["vet".to_string(), "./...".to_string()],
            ),
            _ => return None,
        });
    }
    None
}

fn tool_stop_button(
    tokens: &Arc<dyn larkline_contract::ports::callback::CallbackTokenPort>,
    scope: &str,
    locale: larkline_i18n::Localizer,
) -> PanelCardButton {
    PanelCardButton::new(
        locale.t("commands.coding.checks.stop", &[]),
        serde_json::json!({
            "__bridge_cb": true,
            "action": "tool_stop",
            "scope": scope,
            "token": tokens.sign(scope, "tool_stop"),
        }),
        "danger",
    )
}

struct ToolCardView<'a> {
    cards: &'a Arc<dyn larkline_contract::ports::cards::CardRenderer>,
    tokens: &'a Arc<dyn larkline_contract::ports::callback::CallbackTokenPort>,
    scope: &'a str,
    kind: &'a str,
    display: &'a str,
    status: &'a str,
    body: &'a str,
    running: bool,
    locale: larkline_i18n::Localizer,
}

fn render_tool_card(view: ToolCardView<'_>) -> larkline_kernel::domain::card::RenderedCard {
    let ToolCardView {
        cards,
        tokens,
        scope,
        kind,
        display,
        status,
        body,
        running,
        locale,
    } = view;
    let mut markdown = larkline_i18n::tr!(
        locale,
        "commands.coding.checks.card_header",
        kind = kind,
        display = display,
        status = status
    );
    if !body.trim().is_empty() {
        markdown.push_str("```\n");
        markdown.push_str(body.trim());
        markdown.push_str("\n```");
    }
    let buttons = if running {
        vec![tool_stop_button(tokens, scope, locale)]
    } else {
        Vec::new()
    };
    let title = format!("{kind} · {display}");
    cards.panel_card(&PanelCardInput {
        locale,
        title: &title,
        markdown: &markdown,
        buttons: &buttons,
    })
}

async fn read_tool_pipe<R: AsyncReadExt + Unpin>(mut reader: R, buffer: Arc<StdMutex<String>>) {
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let text = String::from_utf8_lossy(&chunk[..count]);
                let mut guard = buffer.lock().unwrap_or_else(|error| error.into_inner());
                guard.push_str(&text);
                if guard.chars().count() > OUTPUT_LIMIT * 3 {
                    let tail: String = guard
                        .chars()
                        .rev()
                        .take(OUTPUT_LIMIT * 2)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    *guard = tail;
                }
            }
        }
    }
}

pub(crate) async fn handle_tool_command(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    kind: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    if bridge
        .tool_runs
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .contains_key(&scope)
    {
        return CommandOutcome::reply(locale.t("commands.coding.checks.busy", &[]));
    }
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd = effective.cwd;
    let Some((program, args)) = detect_tool_command(kind, &cwd).await else {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.coding.checks.command_not_detected",
            cwd = cwd.display(),
            kind = kind
        ));
    };
    let display = format!("{program} {}", args.join(" ")).trim().to_string();
    let transport = Arc::clone(&bridge.transport);
    let cards = Arc::clone(&bridge.cards);
    let tokens: Arc<dyn larkline_contract::ports::callback::CallbackTokenPort> =
        Arc::clone(&bridge.tokens);
    let scope_clone = scope.clone();
    let chat_id = message.chat_id.0.clone();
    let source = message.message_id.0.clone();
    let kind = kind.to_string();
    let initial = render_tool_card(ToolCardView {
        cards: &cards,
        tokens: &tokens,
        scope: &scope,
        kind: &kind,
        display: &display,
        status: &locale.t("card.tool.running", &[]),
        body: "",
        running: true,
        locale,
    });
    let initial_id = crate::presentation::reply::send_card(
        &*transport,
        &scope,
        &chat_id,
        Some(&source),
        &initial,
    )
    .await
    .ok()
    .map(|id| id.0);
    let tool_runs = Arc::clone(&bridge.tool_runs);
    let finished = Arc::new(AtomicBool::new(false));
    let finished_for_task = Arc::clone(&finished);
    let kind_for_task = kind.clone();
    let display_for_task = display.clone();
    let handle = tokio::spawn(async move {
        let kind = kind_for_task;
        let display = display_for_task;
        let locale = locale;
        let mut message_id = initial_id;
        let mut child = match TokioCommand::new(&program)
            .args(&args)
            .current_dir(&cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                let markdown = larkline_i18n::tr!(
                    locale,
                    "commands.coding.checks.spawn_failed",
                    error = error
                );
                let card = render_tool_card(ToolCardView {
                    cards: &cards,
                    tokens: &tokens,
                    scope: &scope_clone,
                    kind: &kind,
                    display: &display,
                    status: &locale.t("card.tool.failed", &[]),
                    body: &markdown,
                    running: false,
                    locale,
                });
                if let Some(id) = message_id.as_deref() {
                    let _ = transport.update_card_message(id, &card).await;
                } else {
                    let _ = crate::presentation::reply::send_card(
                        &*transport,
                        &scope_clone,
                        &chat_id,
                        Some(&source),
                        &card,
                    )
                    .await;
                }
                finished_for_task.store(true, Ordering::SeqCst);
                tool_runs
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(&scope_clone);
                return;
            }
        };
        let stdout_buf = Arc::new(StdMutex::new(String::new()));
        let stderr_buf = Arc::new(StdMutex::new(String::new()));
        let stdout_reader = child
            .stdout
            .take()
            .map(|pipe| tokio::spawn(read_tool_pipe(pipe, stdout_buf.clone())));
        let stderr_reader = child
            .stderr
            .take()
            .map(|pipe| tokio::spawn(read_tool_pipe(pipe, stderr_buf.clone())));
        let started = Instant::now();
        let mut last_update = Instant::now();
        let final_status;
        let mut timed_out = false;
        loop {
            let status = child.try_wait().ok().flatten();
            if last_update.elapsed() >= Duration::from_millis(700) || status.is_some() {
                let output = {
                    let stdout = stdout_buf
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .clone();
                    let stderr = stderr_buf
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .clone();
                    if stderr.trim().is_empty() {
                        stdout
                    } else if stdout.trim().is_empty() {
                        stderr
                    } else {
                        format!("{stdout}\n{stderr}")
                    }
                };
                let (shown, _) = truncate_output(output.trim(), OUTPUT_LIMIT);
                let status_label = if status.is_some() {
                    locale.t("commands.coding.checks.status_finished", &[])
                } else if timed_out {
                    locale.t("commands.coding.checks.status_timed_out", &[])
                } else {
                    locale.t("card.tool.running", &[])
                };
                let card = render_tool_card(ToolCardView {
                    cards: &cards,
                    tokens: &tokens,
                    scope: &scope_clone,
                    kind: &kind,
                    display: &display,
                    status: &status_label,
                    body: &shown,
                    running: status.is_none() && !timed_out,
                    locale,
                });
                if let Some(id) = message_id.as_deref() {
                    if transport.update_card_message(id, &card).await.is_err()
                        && let Ok(id) = crate::presentation::reply::send_card(
                            &*transport,
                            &scope_clone,
                            &chat_id,
                            Some(&source),
                            &card,
                        )
                        .await
                    {
                        message_id = Some(id.0);
                    }
                } else if let Ok(id) = crate::presentation::reply::send_card(
                    &*transport,
                    &scope_clone,
                    &chat_id,
                    Some(&source),
                    &card,
                )
                .await
                {
                    message_id = Some(id.0);
                }
                last_update = Instant::now();
            }
            if let Some(status) = status {
                final_status = Some(status);
                break;
            }
            if started.elapsed() > COMMAND_TIMEOUT {
                let _ = child.kill().await;
                timed_out = true;
                final_status = child.try_wait().ok().flatten();
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if let Some(reader) = stdout_reader {
            let _ = tokio::time::timeout(Duration::from_secs(2), reader).await;
        }
        if let Some(reader) = stderr_reader {
            let _ = tokio::time::timeout(Duration::from_secs(2), reader).await;
        }
        let output = {
            let stdout = stdout_buf
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            let stderr = stderr_buf
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if stderr.trim().is_empty() {
                stdout
            } else if stdout.trim().is_empty() {
                stderr
            } else {
                format!("{stdout}\n{stderr}")
            }
        };
        if !output.trim().is_empty() {
            let _ = transport
                .send_file(
                    &chat_id,
                    format!("larkline-{kind}.log"),
                    output.clone().into_bytes(),
                )
                .await;
        }
        let (shown, truncated) = truncate_output(output.trim(), OUTPUT_LIMIT);
        let summary_status = if timed_out {
            locale.t("commands.coding.checks.summary_timeout", &[])
        } else if final_status.as_ref().is_some_and(|status| status.success()) {
            locale.t("card.tool.completed", &[])
        } else {
            locale.t("card.tool.failed", &[])
        };
        let body = if truncated {
            larkline_i18n::tr!(
                locale,
                "commands.coding.checks.output_truncated",
                shown = shown
            )
        } else {
            shown
        };
        let status_line = final_status
            .as_ref()
            .map(|status| format!("{summary_status} · {status}"))
            .unwrap_or(summary_status);
        let card = render_tool_card(ToolCardView {
            cards: &cards,
            tokens: &tokens,
            scope: &scope_clone,
            kind: &kind,
            display: &display,
            status: &status_line,
            body: &body,
            running: false,
            locale,
        });
        if let Some(id) = message_id.as_deref() {
            let _ = transport.update_card_message(id, &card).await;
        } else {
            let _ = crate::presentation::reply::send_card(
                &*transport,
                &scope_clone,
                &chat_id,
                Some(&source),
                &card,
            )
            .await;
        }
        finished_for_task.store(true, Ordering::SeqCst);
        tool_runs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&scope_clone);
    });
    bridge
        .tool_runs
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(scope.clone(), handle.abort_handle());
    if finished.load(Ordering::SeqCst) {
        bridge
            .tool_runs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&scope);
    }
    CommandOutcome::reply(larkline_i18n::tr!(
        locale,
        "commands.coding.checks.submitted",
        kind = kind,
        display = display
    ))
}
