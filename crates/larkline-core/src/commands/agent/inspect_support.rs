use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::chat::CoreRuntime;
use larkline_kernel::config::ProviderId;
pub(super) fn home() -> Option<PathBuf> {
    crate::chat::path::home_directory()
}

pub(super) fn path_lines(root: &Path, entries: &[PathBuf]) -> Vec<String> {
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

pub(super) fn read_json_object(path: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub(super) fn json_mcp_names(value: &serde_json::Value) -> Vec<String> {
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

pub(super) fn toml_mcp_names(path: &Path) -> Vec<String> {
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

pub(super) fn mcp_entries(path: &Path) -> Vec<String> {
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

pub(super) fn skill_names(dir: &Path) -> Vec<String> {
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
pub(super) fn provider_transport_label(bridge: &Arc<CoreRuntime>, kind: ProviderId) -> String {
    let profile = bridge.live_profile();
    crate::commands::agent_transport(&profile, kind)
        .as_str()
        .to_string()
}

/// Whether the legacy file-layout inspectors (mcp/memory/skills) know this
/// provider's config locations. Custom and preset ACP providers have no
/// hardcoded path metadata yet and must report unsupported rather than
/// guessing built-in paths.
pub(super) fn inspect_supported_provider(kind: ProviderId) -> bool {
    matches!(
        kind.as_str(),
        "claude" | "codex" | "opencode" | "pi" | "omp"
    )
}
