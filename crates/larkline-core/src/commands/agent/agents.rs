use std::path::PathBuf;

use super::inspect_support::*;
use super::*;

#[derive(Debug, Clone)]
struct SubagentEntry {
    name: String,
    description: String,
    path: PathBuf,
}

fn parse_frontmatter(content: &str) -> (std::collections::BTreeMap<String, String>, String) {
    let mut meta = std::collections::BTreeMap::new();
    let mut body = content;
    if let Some(rest) = content.strip_prefix("---\n")
        && let Some(end) = rest.find("\n---")
    {
        let (head, tail) = rest.split_at(end);
        for line in head.lines() {
            if let Some((key, value)) = line.split_once(':') {
                meta.insert(
                    key.trim().to_ascii_lowercase(),
                    value.trim().trim_matches('"').to_string(),
                );
            }
        }
        body = tail.trim_start_matches("\n---").trim_start();
    }
    (meta, body.to_string())
}

fn discover_subagents(roots: &[PathBuf]) -> Vec<SubagentEntry> {
    let mut found = Vec::new();
    for root in roots {
        let Ok(canonical_root) = root.canonicalize() else {
            continue;
        };
        let Ok(entries) = std::fs::read_dir(&canonical_root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_safe_file = std::fs::symlink_metadata(&path)
                .is_ok_and(|meta| meta.file_type().is_file() && meta.len() <= 1024 * 1024)
                && path
                    .canonicalize()
                    .is_ok_and(|canonical| canonical.starts_with(&canonical_root));
            if !is_safe_file
                || path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_none_or(|ext| !ext.eq_ignore_ascii_case("md"))
            {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            let (meta, body) = parse_frontmatter(&content);
            let name = meta
                .get("name")
                .filter(|name| !name.trim().is_empty())
                .cloned()
                .or_else(|| {
                    path.file_stem()
                        .and_then(|stem| stem.to_str())
                        .map(str::to_string)
                })
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let description = meta
                .get("description")
                .filter(|description| !description.trim().is_empty())
                .cloned()
                .or_else(|| {
                    body.lines()
                        .map(str::trim)
                        .find(|line| !line.is_empty() && !line.starts_with('#'))
                        .map(str::to_string)
                })
                .unwrap_or_default();
            let description = larkline_kernel::domain::text::truncate_chars(
                &description.split_whitespace().collect::<Vec<_>>().join(" "),
                200,
            );
            found.push(SubagentEntry {
                name,
                description,
                path,
            });
        }
    }
    found.sort_by(|left, right| left.name.cmp(&right.name));
    found.dedup_by(|left, right| left.name == right.name);
    found
}

pub(crate) async fn handle_agents(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let profile = bridge.live_profile();
    let spec = inspector_spec(&profile, effective.agent);
    let home = home();
    let declared = spec
        .as_ref()
        .is_some_and(|spec| !spec.subagent_roots.is_empty());
    let roots = spec
        .as_ref()
        .map(|spec| resolve_paths(&spec.subagent_roots, &effective.cwd, home.as_deref()))
        .unwrap_or_default();
    if !declared {
        return CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.subagents_unsupported",
            name = crate::commands::provider_display_name(&profile, effective.agent)
        ));
    }
    let entries = discover_subagents(&roots);
    let tokens: Vec<&str> = args.split_whitespace().collect();
    match tokens.as_slice() {
        [] | ["list"] => {
            let mut lines = vec![larkline_i18n::tr!(
                locale,
                "commands.agent.subagents_header",
                name = crate::commands::provider_display_name(&profile, effective.agent)
            )];
            if entries.is_empty() {
                lines.push(locale.t("commands.agent.subagents_none", &[]));
            } else {
                for entry in &entries {
                    if entry.description.is_empty() {
                        lines.push(format!("- `{}`", entry.name));
                    } else {
                        lines.push(format!("- `{}` · {}", entry.name, entry.description));
                    }
                }
            }
            lines.push(locale.t("commands.agent.subagents_readonly_hint", &[]));
            CommandOutcome::reply(lines.join("\n"))
        }
        ["show", raw] => {
            let Some(entry) = entries.iter().find(|entry| entry.name == *raw) else {
                return CommandOutcome::reply(larkline_i18n::tr!(
                    locale,
                    "commands.agent.subagents_not_found",
                    name = raw
                ));
            };
            let mut lines = vec![
                format!("subagent: `{}`", entry.name),
                format!("path: `{}`", home_label(&entry.path, home.as_deref())),
            ];
            if !entry.description.is_empty() {
                lines.push(format!("description: {}", entry.description));
            }
            lines.push(locale.t("commands.agent.subagents_readonly_hint", &[]));
            CommandOutcome::reply(lines.join("\n"))
        }
        ["use", raw] => CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.agent.subagents_use_unsupported",
            name = raw,
            provider = crate::commands::provider_display_name(&profile, effective.agent)
        )),
        _ => CommandOutcome::reply(locale.t("commands.agent.agents_usage", &[])),
    }
}
