use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::chat::CoreRuntime;
use crate::config::ProfileConfig;
use larkline_kernel::config::ProviderId;
use larkline_kernel::provider_catalog::{InspectorPath, InspectorSpec};

pub(super) fn home() -> Option<PathBuf> {
    crate::chat::path::home_directory()
}

pub(super) fn inspector_spec(profile: &ProfileConfig, kind: ProviderId) -> Option<InspectorSpec> {
    larkline_kernel::provider_catalog::ProviderCatalog::effective(profile)
        .get(&kind)
        .map(|definition| definition.inspectors.clone())
        .filter(|spec| !spec.is_empty())
}

fn contained_path(base: &Path, rel: &str) -> Option<PathBuf> {
    let canonical_base = base.canonicalize().ok()?;
    let canonical_target = base.join(rel).canonicalize().ok()?;
    canonical_target
        .starts_with(&canonical_base)
        .then_some(canonical_target)
}

pub(super) fn resolve_paths(
    paths: &[InspectorPath],
    cwd: &Path,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut resolved: Vec<PathBuf> = paths
        .iter()
        .filter_map(|path| match path {
            InspectorPath::Project(rel) => contained_path(cwd, rel),
            InspectorPath::Home(rel) => home.and_then(|home| contained_path(home, rel)),
        })
        .collect();
    resolved.sort();
    resolved.dedup();
    resolved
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
    let Ok(canonical_dir) = dir.canonicalize() else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_safe_dir = std::fs::symlink_metadata(&path)
            .is_ok_and(|meta| meta.file_type().is_dir())
            && path
                .canonicalize()
                .is_ok_and(|canonical| canonical.starts_with(&canonical_dir));
        if !is_safe_dir {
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
        if has_skill && let Some(name) = path.file_name().and_then(|name| name.to_str()) {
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

pub(super) fn home_label(path: &Path, home: Option<&Path>) -> String {
    home.and_then(|home| {
        path.strip_prefix(home)
            .ok()
            .map(|rest| format!("~/{}", rest.display()))
    })
    .unwrap_or_else(|| path.display().to_string())
}
