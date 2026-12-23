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
    // `AllowOnce` is the only option safe to select automatically. A
    // permanent `AllowAlways` grant must be chosen explicitly through human
    // approval; never auto-select it just because `AllowOnce` is absent.
    if let Some(index) = select_option_by_kind(options, &[PermissionOptionKind::AllowOnce]) {
        PermissionPolicyDecision::Selected {
            option_index: index,
            kind: options[index].kind,
            reason,
        }
    } else if options
        .iter()
        .any(|option| option.kind == PermissionOptionKind::AllowAlways)
    {
        PermissionPolicyDecision::RequiresApproval {
            reason: "allow-always requires explicit approval when allow-once is unavailable",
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
///
/// Secrets embedded in commands or raw input are conservatively redacted
/// before the preview is truncated or rendered.
pub fn permission_preview(tool_call: &ToolCallUpdate) -> String {
    let mut out = String::new();
    if let Some(input) = tool_call.fields.raw_input.as_ref() {
        if let Some(command) = input
            .get("command")
            .and_then(serde_json::Value::as_str)
            .filter(|command| !command.trim().is_empty())
        {
            push_preview_part(&mut out, &format!("$ {}", redact_sensitive_text(command)));
        } else if !input.is_null()
            && let Ok(compact) = serde_json::to_string(input)
        {
            push_preview_part(&mut out, &redact_sensitive_text(&compact));
        }
    }
    if out.chars().count() < PREVIEW_BUILD_MAX_CHARS
        && let Some(locations) = tool_call.fields.locations.as_ref()
    {
        for location in locations {
            let text = redact_sensitive_text(&location.path.display().to_string());
            if !push_preview_part(&mut out, &text) {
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
                if !push_preview_part(&mut out, &redact_sensitive_text(&header)) {
                    break;
                }
                for line in diff.new_text.lines().take(60) {
                    let line = redact_sensitive_text(line);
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

/// Conservative, case-insensitive detection of secret-bearing field names.
///
/// The same predicate is shared by card previews, profile config scrubbing and
/// persistence payload redaction so no layer keeps a narrower denylist.
pub fn is_sensitive_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|c| !matches!(c, '_' | '-' | ' ' | '\t'))
        .flat_map(char::to_lowercase)
        .collect();
    if normalized.is_empty() {
        return false;
    }
    matches!(
        normalized.as_str(),
        "authorization"
            | "proxyauthorization"
            | "cookie"
            | "setcookie"
            | "token"
            | "bearertoken"
            | "accesstoken"
            | "refreshtoken"
            | "idtoken"
            | "apikey"
            | "xapikey"
            | "secret"
            | "secrets"
            | "clientsecret"
            | "appsecret"
            | "password"
            | "passwd"
            | "pwd"
            | "credential"
            | "credentials"
            | "privatekey"
            | "secretkey"
            | "sessiontoken"
            | "sessionkey"
            | "auth"
            | "authtoken"
            | "authorizationtoken"
    ) || normalized.ends_with("secret")
        || normalized.ends_with("password")
        || normalized.ends_with("passwd")
        || normalized.ends_with("token")
        || normalized.ends_with("apikey")
        || normalized.ends_with("privatekey")
        || normalized.ends_with("cookie")
        || normalized.ends_with("credential")
        || normalized.ends_with("credentials")
}

/// Conservative free-text redaction for commands, previews, descriptions and
/// log-like payload strings.
///
/// Redacts `Bearer <token>` values, sensitive `key=value` / `key: value`
/// pairs (including quoted JSON keys) and common token prefixes while leaving
/// unrelated text and identifiers intact.
pub fn redact_sensitive_text(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        let boundary_before = i == 0 || !is_ascii_key_char(bytes[i - 1]);

        if boundary_before {
            // Standalone bearer credentials ("Bearer abc.def").
            if starts_with_ascii_case(&bytes[i..], "Bearer") {
                let after = i + "Bearer".len();
                if after < bytes.len() && bytes[after].is_ascii_whitespace() {
                    let mut j = after;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    let start = j;
                    while j < bytes.len() && !is_value_delimiter(bytes[j]) {
                        j += 1;
                    }
                    if j > start {
                        out.push_str(&input[i..start]);
                        out.push_str("[REDACTED]");
                        i = j;
                        continue;
                    }
                }
            }

            // Sensitive key/value pairs, optionally with a quoted key.
            let (key_start, quote) = if b == b'"' || b == b'\'' || b == b'`' {
                (i + 1, Some(b))
            } else {
                (i, None)
            };
            let mut key_end = key_start;
            while key_end < bytes.len() && is_ascii_key_char(bytes[key_end]) {
                key_end += 1;
            }
            if key_end > key_start {
                let key = &input[key_start..key_end];
                let after_key = if let Some(q) = quote {
                    if key_end < bytes.len() && bytes[key_end] == q {
                        key_end + 1
                    } else {
                        key_end
                    }
                } else {
                    key_end
                };
                if is_sensitive_key(key) {
                    let mut sep = after_key;
                    while sep < bytes.len() && bytes[sep].is_ascii_whitespace() {
                        sep += 1;
                    }
                    if sep < bytes.len() && (bytes[sep] == b':' || bytes[sep] == b'=') {
                        let mut value_start = sep + 1;
                        while value_start < bytes.len() && bytes[value_start].is_ascii_whitespace()
                        {
                            value_start += 1;
                        }
                        if value_start < bytes.len() {
                            let value_quote = if matches!(bytes[value_start], b'"' | b'\'' | b'`') {
                                Some(bytes[value_start])
                            } else {
                                None
                            };
                            let content_start =
                                value_quote.map_or(value_start, |_| value_start + 1);
                            let mut content_end = content_start;
                            if let Some(q) = value_quote {
                                while content_end < bytes.len() && bytes[content_end] != q {
                                    content_end += 1;
                                }
                            } else if let Some(scheme_len) =
                                ["Bearer", "Basic"].iter().find_map(|scheme| {
                                    starts_with_ascii_case(&bytes[content_start..], scheme)
                                        .then_some(scheme.len())
                                })
                            {
                                let after_scheme = content_start + scheme_len;
                                if after_scheme < bytes.len()
                                    && bytes[after_scheme].is_ascii_whitespace()
                                {
                                    let mut token_end = after_scheme;
                                    while token_end < bytes.len()
                                        && bytes[token_end].is_ascii_whitespace()
                                    {
                                        token_end += 1;
                                    }
                                    while token_end < bytes.len()
                                        && !bytes[token_end].is_ascii_whitespace()
                                        && !is_value_delimiter(bytes[token_end])
                                    {
                                        token_end += 1;
                                    }
                                    content_end = token_end;
                                }
                            }
                            if content_end == content_start && value_quote.is_none() {
                                while content_end < bytes.len()
                                    && !is_value_delimiter(bytes[content_end])
                                    && !bytes[content_end].is_ascii_whitespace()
                                {
                                    content_end += 1;
                                }
                            }
                            if content_end > content_start || value_quote.is_some() {
                                out.push_str(&input[i..content_start]);
                                out.push_str("[REDACTED]");
                                if let Some(q) = value_quote {
                                    if content_end < bytes.len() && bytes[content_end] == q {
                                        out.push(q as char);
                                        i = content_end + 1;
                                    } else {
                                        i = content_end;
                                    }
                                } else {
                                    i = content_end;
                                }
                                continue;
                            }
                        }
                    }
                }
            }

            // Common opaque credential prefixes even without a key label.
            let mut redacted_prefix = false;
            for prefix in [
                "sk-",
                "ghp_",
                "gho_",
                "ghu_",
                "ghs_",
                "github_pat_",
                "xoxb-",
                "xoxp-",
                "xoxa-",
                "AKIA",
                "ASIA",
            ] {
                if starts_with_ascii_case(&bytes[i..], prefix) {
                    let mut j = i + prefix.len();
                    while j < bytes.len() && !is_value_delimiter(bytes[j]) {
                        j += 1;
                    }
                    if j > i + prefix.len() {
                        out.push_str("[REDACTED]");
                        i = j;
                        redacted_prefix = true;
                        break;
                    }
                }
            }
            if redacted_prefix {
                continue;
            }
        }

        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn starts_with_ascii_case(haystack: &[u8], needle: &str) -> bool {
    haystack.len() >= needle.len()
        && haystack[..needle.len()].eq_ignore_ascii_case(needle.as_bytes())
}

fn is_ascii_key_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn is_value_delimiter(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(
            byte,
            b',' | b';' | b'&' | b'}' | b']' | b')' | b'<' | b'>' | b'"' | b'\'' | b'`'
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use larkline_kernel::domain::acp::{
        DiffContent, ToolCallContent, ToolCallFields, ToolCallLocation,
    };
    use larkline_kernel::domain::permission::PermissionOptionKind;
    use serde_json::json;
    use std::path::PathBuf;

    fn option(id: &str, kind: PermissionOptionKind) -> PermissionOption {
        PermissionOption {
            option_id: id.to_string(),
            name: id.to_string(),
            kind,
        }
    }

    fn tool(kind: Option<ToolKind>, input: serde_json::Value) -> ToolCallUpdate {
        ToolCallUpdate {
            tool_call_id: "tool-1".to_string(),
            fields: ToolCallFields {
                title: Some("Tool".to_string()),
                name: Some("Tool".to_string()),
                kind,
                raw_input: Some(input),
                locations: Some(vec![ToolCallLocation {
                    path: PathBuf::from("/work/repo/file"),
                }]),
                content: None,
            },
        }
    }

    #[test]
    fn full_access_does_not_auto_select_allow_always_without_allow_once() {
        let cwd = Path::new("/work/repo");
        let tool_call = tool(Some(ToolKind::Execute), json!({"command": "cargo test"}));
        let always_only = vec![option("always", PermissionOptionKind::AllowAlways)];

        let decision =
            select_permission_decision(AccessMode::Full, cwd, &tool_call, &always_only, false);
        assert_eq!(
            decision,
            PermissionPolicyDecision::RequiresApproval {
                reason: "allow-always requires explicit approval when allow-once is unavailable",
            }
        );

        let both = vec![
            option("always", PermissionOptionKind::AllowAlways),
            option("once", PermissionOptionKind::AllowOnce),
        ];
        let decision = select_permission_decision(AccessMode::Full, cwd, &tool_call, &both, false);
        assert_eq!(
            decision,
            PermissionPolicyDecision::Selected {
                option_index: 1,
                kind: PermissionOptionKind::AllowOnce,
                reason: "full: auto-allow",
            }
        );
    }

    #[test]
    fn preview_redacts_commands_raw_input_and_descriptions() {
        let tool_call = tool(
            Some(ToolKind::Execute),
            json!({
                "command": "curl -H 'Authorization: Bearer super-secret-token' https://example.com",
            }),
        );
        let preview = permission_preview(&tool_call);
        assert!(!preview.contains("super-secret-token"), "{preview}");
        assert!(preview.contains("[REDACTED]"), "{preview}");

        // Without a command, the compact raw_input JSON is previewed and
        // sensitive fields are redacted while non-sensitive fields remain.
        let raw_input = tool(
            Some(ToolKind::Other),
            json!({
                "api_key": "sk-live-secret",
                "user": "alice"
            }),
        );
        let preview = permission_preview(&raw_input);
        assert!(!preview.contains("sk-live-secret"), "{preview}");
        assert!(preview.contains("[REDACTED]"), "{preview}");
        assert!(preview.contains("alice"), "{preview}");

        let text = "password=hunter2 token: abc123 safe=value email=user@example.com";
        let redacted = redact_sensitive_text(text);
        assert!(!redacted.contains("hunter2"), "{redacted}");
        assert!(!redacted.contains("abc123"), "{redacted}");
        assert!(redacted.contains("safe=value"), "{redacted}");
        assert!(redacted.contains("email=user@example.com"), "{redacted}");
        assert!(is_sensitive_key("X-Api-Key"));
        assert!(is_sensitive_key("private_key"));
        assert!(!is_sensitive_key("id"));
        assert!(!is_sensitive_key("provider"));
    }

    #[test]
    fn preview_redacts_diff_and_location_secrets() {
        let tool_call = ToolCallUpdate {
            tool_call_id: "tool-2".to_string(),
            fields: ToolCallFields {
                title: Some("Edit".to_string()),
                name: Some("Edit".to_string()),
                kind: Some(ToolKind::Edit),
                raw_input: None,
                locations: Some(vec![ToolCallLocation {
                    path: PathBuf::from("/work/repo/api_key=sk-secret"),
                }]),
                content: Some(vec![ToolCallContent::Diff(DiffContent {
                    path: PathBuf::from("/work/repo/.env"),
                    old_text: None,
                    new_text: "PASSWORD=\"topsecret\"\nnormal line\n".to_string(),
                })]),
            },
        };
        let preview = permission_preview(&tool_call);
        assert!(!preview.contains("sk-secret"), "{preview}");
        assert!(!preview.contains("topsecret"), "{preview}");
        assert!(preview.contains("normal line"), "{preview}");
    }
}
