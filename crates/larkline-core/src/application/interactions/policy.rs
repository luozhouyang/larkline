//! Pure ACP permission policy (access mode + workspace boundary checks).

use std::path::{Component, Path, PathBuf};

use larkline_kernel::domain::acp::{
    PermissionOption, PermissionPolicyDecision, PermissionRequest, ToolCallContent, ToolCallUpdate,
    ToolCategory, ToolKind,
};
use larkline_kernel::domain::permission::{AccessMode, PermissionOptionKind};

const PREVIEW_BUILD_MAX_CHARS: usize = 4_000;

/// Classify an ACP tool call from its kind hint.
pub fn classify_tool_call(tool_call: &ToolCallUpdate) -> ToolCategory {
    match tool_call.fields.kind {
        Some(ToolKind::Read | ToolKind::Search | ToolKind::Think | ToolKind::Fetch) => {
            ToolCategory::ReadOnly
        }
        Some(ToolKind::Edit) => ToolCategory::Edit,
        Some(ToolKind::Execute) => ToolCategory::Execute,
        Some(ToolKind::Delete) => ToolCategory::Delete,
        Some(ToolKind::Move) => ToolCategory::Move,
        Some(_) | None => ToolCategory::Unknown,
    }
}

/// Display label for a tool kind (card metadata and audit logs).
pub fn tool_kind_label(kind: Option<ToolKind>) -> &'static str {
    match kind {
        Some(ToolKind::Read) => "read",
        Some(ToolKind::Edit) => "edit",
        Some(ToolKind::Delete) => "delete",
        Some(ToolKind::Move) => "move",
        Some(ToolKind::Search) => "search",
        Some(ToolKind::Execute) => "execute",
        Some(ToolKind::Think) => "think",
        Some(ToolKind::Fetch) => "fetch",
        Some(ToolKind::SwitchMode) => "switch_mode",
        Some(_) | None => "other",
    }
}

/// Title shown on the card for a tool call.
pub fn tool_call_title(tool_call: &ToolCallUpdate) -> String {
    tool_call
        .fields
        .title
        .clone()
        .or_else(|| tool_call.fields.name.clone())
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| tool_call.tool_call_id.clone())
}

/// Pure permission policy: full / read-only / workspace, with `headless`
/// turning every human-required case into an automatic rejection.
pub fn select_permission_decision(
    access: AccessMode,
    cwd: &Path,
    tool_call: &ToolCallUpdate,
    options: &[PermissionOption],
    headless: bool,
) -> PermissionPolicyDecision {
    let category = classify_tool_call(tool_call);
    let base = match access {
        AccessMode::Full => select_allow_decision(options, "full: auto-allow"),
        AccessMode::ReadOnly => match category {
            ToolCategory::ReadOnly => select_allow_decision(options, "read-only: read/search tool"),
            ToolCategory::Edit => reject_decision(options, "read-only: edit is not allowed"),
            ToolCategory::Execute => reject_decision(options, "read-only: execute is not allowed"),
            ToolCategory::Delete => reject_decision(options, "read-only: delete is not allowed"),
            ToolCategory::Move => reject_decision(options, "read-only: move is not allowed"),
            ToolCategory::Unknown => reject_decision(options, "read-only: unknown tool"),
        },
        AccessMode::Workspace => match category {
            ToolCategory::ReadOnly => select_allow_decision(options, "workspace: read/search tool"),
            ToolCategory::Edit => {
                if edit_locations_within_workspace(cwd, tool_call) {
                    select_allow_decision(options, "workspace: edit inside cwd")
                } else {
                    PermissionPolicyDecision::RequiresApproval {
                        reason: "workspace: edit outside cwd or missing locations",
                    }
                }
            }
            ToolCategory::Execute => PermissionPolicyDecision::RequiresApproval {
                reason: "workspace: execute requires approval",
            },
            ToolCategory::Delete => PermissionPolicyDecision::RequiresApproval {
                reason: "workspace: delete requires approval",
            },
            ToolCategory::Move => PermissionPolicyDecision::RequiresApproval {
                reason: "workspace: move requires approval",
            },
            ToolCategory::Unknown => PermissionPolicyDecision::RequiresApproval {
                reason: "workspace: unknown tool requires approval",
            },
        },
    };

    if headless && let PermissionPolicyDecision::RequiresApproval { reason } = base {
        return match reject_decision(options, reason) {
            PermissionPolicyDecision::Selected {
                option_index, kind, ..
            } => PermissionPolicyDecision::Selected {
                option_index,
                kind,
                reason: "headless: approval required; auto-rejected",
            },
            other => other,
        };
    }
    base
}

fn select_allow_decision(
    options: &[PermissionOption],
    reason: &'static str,
) -> PermissionPolicyDecision {
    if let Some(index) = select_option_by_kind(
        options,
        &[
            PermissionOptionKind::AllowOnce,
            PermissionOptionKind::AllowAlways,
        ],
    ) {
        PermissionPolicyDecision::Selected {
            option_index: index,
            kind: options[index].kind,
            reason,
        }
    } else {
        PermissionPolicyDecision::Cancelled {
            reason: "no allow option offered",
        }
    }
}

fn reject_decision(options: &[PermissionOption], reason: &'static str) -> PermissionPolicyDecision {
    if let Some(index) = select_option_by_kind(
        options,
        &[
            PermissionOptionKind::RejectOnce,
            PermissionOptionKind::RejectAlways,
        ],
    ) {
        PermissionPolicyDecision::Selected {
            option_index: index,
            kind: options[index].kind,
            reason,
        }
    } else {
        PermissionPolicyDecision::Cancelled {
            reason: "no reject option offered",
        }
    }
}

fn select_option_by_kind(
    options: &[PermissionOption],
    prefs: &[PermissionOptionKind],
) -> Option<usize> {
    for kind in prefs {
        if let Some(index) = options.iter().position(|option| option.kind == *kind) {
            return Some(index);
        }
    }
    None
}

fn edit_locations_within_workspace(cwd: &Path, tool_call: &ToolCallUpdate) -> bool {
    let Some(locations) = tool_call.fields.locations.as_ref() else {
        return false;
    };
    if locations.is_empty() || cwd.as_os_str().is_empty() {
        return false;
    }
    let cwd_absolute = absolute_path(cwd);
    let Some(cwd_real) = resolve_path_symlinks(&cwd_absolute, 0) else {
        return false;
    };
    locations.iter().all(|location| {
        if location.path.as_os_str().is_empty() {
            return false;
        }
        let target_absolute = if location.path.is_absolute() {
            location.path.clone()
        } else {
            cwd_absolute.join(&location.path)
        };
        let Some(real_target) = resolve_path_symlinks(&target_absolute, 0) else {
            return false;
        };
        real_target != cwd_real && real_target.starts_with(&cwd_real)
    })
}

fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn resolve_path_symlinks(path: &Path, depth: u32) -> Option<PathBuf> {
    const MAX_SYMLINK_DEPTH: u32 = 40;
    if depth > MAX_SYMLINK_DEPTH {
        return None;
    }
    let components: Vec<Component<'_>> = path.components().collect();
    let mut resolved = PathBuf::new();
    for (index, component) in components.iter().enumerate() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                resolved.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(part) => {
                resolved.push(part);
                match std::fs::symlink_metadata(&resolved) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        let target = std::fs::read_link(&resolved).ok()?;
                        let parent = resolved.parent().unwrap_or_else(|| Path::new(""));
                        let mut rest = if target.is_absolute() {
                            target
                        } else {
                            parent.join(target)
                        };
                        for remaining in components.iter().skip(index + 1) {
                            rest.push(remaining.as_os_str());
                        }
                        return resolve_path_symlinks(&rest, depth + 1);
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return None,
                }
            }
        }
    }
    Some(resolved)
}

fn truncate_chars(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_string();
    }
    let mut out: String = value.chars().take(max).collect();
    out.push('…');
    out
}

fn push_preview_part(out: &mut String, part: &str) -> bool {
    if out.chars().count() >= PREVIEW_BUILD_MAX_CHARS {
        return false;
    }
    if !out.is_empty() {
        out.push('\n');
    }
    let remaining = PREVIEW_BUILD_MAX_CHARS.saturating_sub(out.chars().count());
    out.push_str(&truncate_chars(part, remaining));
    out.chars().count() < PREVIEW_BUILD_MAX_CHARS
}

/// Build a short, bounded preview of the tool input/locations/diff for cards.
pub fn permission_preview(tool_call: &ToolCallUpdate) -> String {
    let mut out = String::new();
    if let Some(input) = tool_call.fields.raw_input.as_ref() {
        if let Some(command) = input
            .get("command")
            .and_then(serde_json::Value::as_str)
            .filter(|command| !command.trim().is_empty())
        {
            push_preview_part(&mut out, &format!("$ {command}"));
        } else if !input.is_null()
            && let Ok(compact) = serde_json::to_string(input)
        {
            push_preview_part(&mut out, &compact);
        }
    }
    if out.chars().count() < PREVIEW_BUILD_MAX_CHARS
        && let Some(locations) = tool_call.fields.locations.as_ref()
    {
        for location in locations {
            if !push_preview_part(&mut out, &location.path.display().to_string()) {
                break;
            }
        }
    }
    if out.chars().count() < PREVIEW_BUILD_MAX_CHARS
        && let Some(content) = tool_call.fields.content.as_ref()
    {
        'diffs: for item in content {
            if let ToolCallContent::Diff(diff) = item {
                let header = format!("--- {0}\n+++ {0}", diff.path.display());
                if !push_preview_part(&mut out, &header) {
                    break;
                }
                for line in diff.new_text.lines().take(60) {
                    if !push_preview_part(&mut out, &format!("+{line}")) {
                        break 'diffs;
                    }
                }
            }
        }
    }
    out
}

/// Select the option id matching a policy decision, if any.
pub fn outcome_for_decision(
    decision: PermissionPolicyDecision,
    request: &PermissionRequest,
) -> larkline_kernel::domain::acp::PermissionOutcome {
    use larkline_kernel::domain::acp::PermissionOutcome;
    match decision {
        PermissionPolicyDecision::Selected { option_index, .. } => request
            .options
            .get(option_index)
            .map(|option| PermissionOutcome::Selected {
                option_id: option.option_id.clone(),
            })
            .unwrap_or(PermissionOutcome::Cancelled),
        PermissionPolicyDecision::Cancelled { .. }
        | PermissionPolicyDecision::RequiresApproval { .. } => PermissionOutcome::Cancelled,
    }
}

/// Reject automatically when no interactive operator/options can decide.
pub fn auto_reject_outcome(
    options: &[PermissionOption],
) -> larkline_kernel::domain::acp::PermissionOutcome {
    use larkline_kernel::domain::acp::PermissionOutcome;
    // Prefer `reject_once` over `reject_always`, matching the policy matrix.
    if let Some(index) = select_option_by_kind(
        options,
        &[
            PermissionOptionKind::RejectOnce,
            PermissionOptionKind::RejectAlways,
        ],
    ) {
        PermissionOutcome::Selected {
            option_id: options[index].option_id.clone(),
        }
    } else {
        PermissionOutcome::Cancelled
    }
}
