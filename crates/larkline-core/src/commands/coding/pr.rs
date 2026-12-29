use std::time::Duration;

use super::git::git_output;
use super::*;
pub(crate) async fn handle_pr(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd = effective.cwd;
    let branch = match git_output(&cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).await {
        Ok(branch) => branch,
        Err(error) => {
            return CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.coding.pr.not_git_repo",
                error = error
            ));
        }
    };
    let remote = git_output(&cwd, &["remote"]).await.unwrap_or_default();
    if args.trim().is_empty() {
        let mut lines = vec![
            format!("PR · branch `{branch}`"),
            format!(
                "remotes: {}",
                if remote.is_empty() { "(none)" } else { &remote }
            ),
            locale.t("commands.coding.pr.usage", &[]),
        ];
        if remote.trim().is_empty() {
            lines.push(locale.t("commands.coding.pr.no_remote_view", &[]));
        } else {
            lines.push(locale.t("commands.coding.pr.host_hint", &[]));
        }
        return CommandOutcome::reply(lines.join("\n"));
    }
    if remote.trim().is_empty() {
        return CommandOutcome::reply(locale.t("commands.coding.pr.no_remote", &[]));
    }
    let gh_available = tokio::process::Command::new("gh")
        .arg("--version")
        .output()
        .await
        .map(|out| out.status.success())
        .unwrap_or(false);
    if !gh_available {
        return CommandOutcome::reply(locale.t("commands.coding.pr.gh_missing", &[]));
    }
    let parts: Vec<&str> = args.split_whitespace().collect();
    let (program, command_args) = match parts.first().copied() {
        Some("create") => {
            let title = parts[1..].join(" ");
            let mut args = vec!["pr".to_string(), "create".to_string(), "--fill".to_string()];
            if !title.is_empty() {
                args = vec![
                    "pr".to_string(),
                    "create".to_string(),
                    "--title".to_string(),
                    title,
                    "--body".to_string(),
                    "Created from larkline".to_string(),
                ];
            }
            ("gh".to_string(), args)
        }
        Some("view") => (
            "gh".to_string(),
            vec![
                "pr".to_string(),
                "view".to_string(),
                "--json".to_string(),
                "number,title,state,url".to_string(),
            ],
        ),
        _ => return CommandOutcome::reply(locale.t("commands.coding.pr.usage_sub", &[])),
    };
    match tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new(&program)
            .args(&command_args)
            .current_dir(&cwd)
            .output(),
    )
    .await
    {
        Ok(Ok(output)) if output.status.success() => {
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout).trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
            CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.coding.pr.result",
                output = truncate_output(text.trim(), OUTPUT_LIMIT).0
            ))
        }
        Ok(Ok(output)) => CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.coding.pr.command_failed",
            output =
                truncate_output(String::from_utf8_lossy(&output.stderr).trim(), OUTPUT_LIMIT).0
        )),
        Ok(Err(error)) => CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.coding.pr.spawn_failed",
            error = error
        )),
        Err(_) => CommandOutcome::reply(locale.t("commands.coding.pr.timeout", &[])),
    }
}
