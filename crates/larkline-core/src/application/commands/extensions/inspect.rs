use std::path::{Path, PathBuf};
use std::sync::Arc;

use larkline_kernel::config::AgentKind;
use larkline_kernel::domain::permission::RunPermissions;

use crate::application::commands::CommandOutcome;
use crate::application::run::{CoreRuntime, scope_key};
use larkline_kernel::domain::message::InboundMessage;

fn home() -> Option<PathBuf> {
    crate::application::path::home_directory()
}

fn path_lines(root: &Path, entries: &[PathBuf]) -> Vec<String> {
    let mut lines = Vec::new();
    for path in entries {
        if path.exists() {
            let label = path
                .strip_prefix(root)
                .map(|value| value.display().to_string())
                .unwrap_or_else(|_| path.display().to_string());
            lines.push(format!("- `{}`", label));
        }
    }
    lines
}

fn read_json_object(path: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn json_mcp_names(value: &serde_json::Value) -> Vec<String> {
    let mut names = Vec::new();
    for key in ["mcpServers", "mcp"] {
        if let Some(entries) = value.get(key).and_then(serde_json::Value::as_object) {
            names.extend(entries.keys().cloned());
        }
    }
    names.sort();
    names.dedup();
    names
}

fn toml_mcp_names(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed
            .strip_prefix("[mcp_servers.")
            .or_else(|| trimmed.strip_prefix("[mcp.servers."))
        else {
            continue;
        };
        let name = rest.split(']').next().unwrap_or("").trim();
        if !name.is_empty() {
            names.push(name.to_string());
        }
    }
    names.sort();
    names.dedup();
    names
}

fn mcp_entries(path: &Path) -> Vec<String> {
    if !path.is_file() {
        return Vec::new();
    }
    if path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
    {
        return toml_mcp_names(path);
    }
    read_json_object(path)
        .map(|value| json_mcp_names(&value))
        .unwrap_or_default()
}

fn skill_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let has_skill = path.join("SKILL.md").is_file()
            || path.read_dir().ok().is_some_and(|mut iter| {
                iter.any(|item| {
                    item.ok().is_some_and(|item| {
                        item.path()
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                    })
                })
            });
        if (has_skill || path.join("SKILL.md").is_file())
            && let Some(name) = path.file_name().and_then(|name| name.to_str())
        {
            names.push(name.to_string());
        }
    }
    names.sort();
    names
}

pub(super) async fn handle_permissions(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let _scope = scope_key(message);
    let profile = bridge.live_profile();
    let permissions = RunPermissions::from_profile(&profile);
    let pending = bridge
        .permissions
        .list_pending()
        .await
        .map(|items| items.len())
        .unwrap_or(0);
    let mut lines = vec![
        "🔐 当前运行权限（只读查看）".to_string(),
        format!("default access: {}", permissions.default_access.as_str()),
        format!("max access: {}", permissions.max_access.as_str()),
        format!(
            "effective access: {}",
            permissions.effective_access().as_str()
        ),
        format!("codex sandbox: {}", permissions.sandbox().as_str()),
        format!(
            "claude permission mode: {}",
            permissions.claude_permission_mode().as_str()
        ),
        format!("pending interactions: {pending}"),
        "修改策略请调整 profile 的 permissions/sandbox 配置；运行时工具审批仍通过交互卡片处理。"
            .to_string(),
    ];
    let audit = bridge.permissions.audit_events();
    if !audit.is_empty() {
        lines.push("最近决策:".to_string());
        for event in audit.iter().rev().take(5) {
            lines.push(format!(
                "- {} · {} · {} · {}{}",
                event.at.format("%Y-%m-%d %H:%M:%S UTC"),
                event.interaction_kind,
                event.action,
                event.result,
                event
                    .operator
                    .as_deref()
                    .map(|operator| format!(" · {operator}"))
                    .unwrap_or_default()
            ));
        }
    }
    CommandOutcome::reply(lines.join("\n"))
}

pub(super) async fn handle_mcp(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let home = home();
    let mut candidates: Vec<PathBuf> = vec![
        effective.cwd.join(".mcp.json"),
        effective.cwd.join("opencode.json"),
        effective.cwd.join(".codex/config.toml"),
    ];
    if let Some(home) = home.as_deref() {
        candidates.extend([
            home.join(".claude.json"),
            home.join(".claude/settings.json"),
            home.join(".codex/config.toml"),
            home.join(".config/opencode/opencode.json"),
            home.join(".pi/agent/settings.json"),
        ]);
    }
    let mut lines = vec![
        format!("🔌 MCP（当前 agent: {}）", effective.agent.display_name()),
        "配置由各 provider CLI 管理；Larkline 只读展示发现的配置。".to_string(),
    ];
    let mut found = false;
    for path in candidates {
        if !path.is_file() {
            continue;
        }
        found = true;
        let names = mcp_entries(&path);
        let label = home
            .as_deref()
            .and_then(|home| {
                path.strip_prefix(home)
                    .ok()
                    .map(|rest| format!("~/{}", rest.display()))
            })
            .unwrap_or_else(|| path.display().to_string());
        if names.is_empty() {
            lines.push(format!("- `{label}`：未解析到 mcpServers 条目"));
        } else {
            lines.push(format!("- `{label}`：{}", names.join(", ")));
        }
    }
    if !found {
        lines.push("未发现 MCP 配置文件。可在 provider CLI 中配置 MCP server。".to_string());
    }
    CommandOutcome::reply(lines.join("\n"))
}

pub(super) async fn handle_skills(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let home = home();
    let mut roots: Vec<PathBuf> = vec![
        effective.cwd.join(".claude/skills"),
        effective.cwd.join(".agents/skills"),
        effective.cwd.join(".opencode/skills"),
        effective.cwd.join(".pi/skills"),
    ];
    if let Some(home) = home.as_deref() {
        roots.extend([
            home.join(".claude/skills"),
            home.join(".agents/skills"),
            home.join(".config/opencode/skills"),
            home.join(".pi/agent/skills"),
        ]);
    }
    let mut lines = vec![
        format!(
            "🧩 Skills（当前 agent: {}）",
            effective.agent.display_name()
        ),
        "Larkline 只读扫描常见 skills 目录，不修改 provider 配置。".to_string(),
    ];
    let mut found = 0usize;
    for root in roots {
        let names = skill_names(&root);
        if names.is_empty() {
            continue;
        }
        found += names.len();
        let label = home
            .as_deref()
            .and_then(|home| {
                root.strip_prefix(home)
                    .ok()
                    .map(|rest| format!("~/{}", rest.display()))
            })
            .filter(|_| !root.starts_with(&effective.cwd))
            .unwrap_or_else(|| root.display().to_string());
        lines.push(format!("- `{label}`：{}", names.join(", ")));
    }
    if found == 0 {
        lines.push("未发现 skills 目录（常见路径：`.claude/skills`、`.agents/skills`、`~/.claude/skills`）。".to_string());
    }
    CommandOutcome::reply(lines.join("\n"))
}

pub(super) async fn handle_memory(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let home = home();
    let mut project_files = vec![
        effective.cwd.join("AGENTS.md"),
        effective.cwd.join("CLAUDE.md"),
        effective.cwd.join(".claude/CLAUDE.md"),
        effective.cwd.join(".cursorrules"),
    ];
    let mut global_files = Vec::new();
    if let Some(home) = home.as_deref() {
        global_files.extend([
            home.join(".claude/CLAUDE.md"),
            home.join(".codex/AGENTS.md"),
            home.join(".pi/agent/AGENTS.md"),
        ]);
    }
    project_files.sort();
    project_files.dedup();
    let mut lines = vec![
        "🧠 Memory / 项目规则（只读）".to_string(),
        format!("cwd: `{}`", effective.cwd.display()),
        "项目文件:".to_string(),
    ];
    let project = path_lines(&effective.cwd, &project_files);
    if project.is_empty() {
        lines.push("  未发现 AGENTS.md / CLAUDE.md 等规则文件".to_string());
    } else {
        lines.extend(project);
    }
    lines.push("全局文件:".to_string());
    let global = home
        .as_deref()
        .map(|home| path_lines(home, &global_files))
        .unwrap_or_default();
    if global.is_empty() {
        lines.push("  未发现全局规则文件".to_string());
    } else {
        lines.extend(global);
    }
    lines.push("可用 `/init` 预览并生成项目说明文件。".to_string());
    CommandOutcome::reply(lines.join("\n"))
}

fn provider_transport_label(bridge: &Arc<CoreRuntime>, kind: AgentKind) -> String {
    let profile = bridge.live_profile();
    crate::application::commands::parser::agent_transport(&profile, kind)
        .as_str()
        .to_string()
}

pub(super) async fn handle_agents(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let profile = bridge.live_profile();
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let registry = bridge.agent_registry();
    let tokens: Vec<&str> = args.split_whitespace().collect();
    match tokens.as_slice() {
        [] | ["list"] => {
            let mut lines = vec![
                "🤖 可用 Agent".to_string(),
                format!("当前: {}", effective.agent.display_name()),
                format!("默认: {}", profile.default_agent().display_name()),
            ];
            for kind in profile.enabled_agents() {
                let availability = registry.availability(kind).await;
                let capabilities = registry
                    .capabilities(kind, Some(effective.cwd.as_path()))
                    .await;
                lines.push(format!(
                    "- {} (`{}`) · transport={} · available={} · subagents={}",
                    kind.display_name(),
                    kind.binary_name(),
                    provider_transport_label(bridge, kind),
                    if availability.available { "yes" } else { "no" },
                    if capabilities.subagents { "yes" } else { "no" }
                ));
            }
            lines.push(
                "使用 `/agents show <provider>` 查看详情；`/task` 提供 Larkline 侧多Agent编排。"
                    .to_string(),
            );
            CommandOutcome::reply(lines.join("\n"))
        }
        ["show", raw] => {
            let Some(kind) = crate::application::commands::parser::parse_provider_id(raw) else {
                return CommandOutcome::reply(format!(
                    "未知 agent：`{raw}`。可用：claude、codex、opencode、pi、omp"
                ));
            };
            let availability = registry.availability(kind).await;
            let capabilities = registry
                .capabilities(kind, Some(effective.cwd.as_path()))
                .await;
            let snapshot = registry
                .runtime_snapshot(kind, Some(effective.cwd.as_path()), None)
                .await;
            let mut lines = vec![
                format!("🤖 {} (`{}`)", kind.display_name(), kind.binary_name()),
                format!("transport: {}", provider_transport_label(bridge, kind)),
                format!(
                    "available: {}{}",
                    if availability.available { "yes" } else { "no" },
                    availability
                        .reason
                        .as_deref()
                        .map(|reason| format!(" ({reason})"))
                        .unwrap_or_default()
                ),
                format!(
                    "binary: {}",
                    availability
                        .binary
                        .as_deref()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "(default)".to_string())
                ),
                format!(
                    "models: {}",
                    larkline_kernel::domain::capabilities::format_options(&capabilities.models)
                ),
                format!(
                    "efforts: {}",
                    larkline_kernel::domain::capabilities::format_options(&capabilities.efforts)
                ),
                format!(
                    "native subagents: {}",
                    if capabilities.subagents {
                        "supported"
                    } else {
                        "unsupported"
                    }
                ),
                format!(
                    "runtime: {}",
                    super::super::runtime_status_label(snapshot.runtime_started)
                ),
            ];
            if !capabilities.native_extensions.is_empty() {
                lines.push(format!(
                    "native extensions: {}",
                    capabilities.native_extensions.join(", ")
                ));
            }
            CommandOutcome::reply(lines.join("\n"))
        }
        _ => CommandOutcome::reply("用法：`/agents [list]` 或 `/agents show <provider>`"),
    }
}
