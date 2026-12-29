use std::time::Duration;

use super::git::git_output;
use super::*;
pub(crate) async fn handle_ci(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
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
                "commands.coding.ci.not_git_repo",
                error = error
            ));
        }
    };
    let gh_available = tokio::process::Command::new("gh")
        .arg("--version")
        .output()
        .await
        .map(|out| out.status.success())
        .unwrap_or(false);
    if !gh_available {
        return CommandOutcome::reply(locale.t("commands.coding.ci.gh_missing", &[]));
    }
    match tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::new("gh")
            .args(["pr", "checks"])
            .current_dir(&cwd)
            .output(),
    )
    .await
    {
        Ok(Ok(output)) => {
            let text = format!(
                "{} {}",
                String::from_utf8_lossy(&output.stdout).trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
            CommandOutcome::reply(format!(
                "CI · `{branch}`\n{}",
                truncate_output(text.trim(), OUTPUT_LIMIT).0
            ))
        }
        Ok(Err(error)) => CommandOutcome::reply(larkline_i18n::tr!(
            locale,
            "commands.coding.ci.spawn_failed",
            error = error
        )),
        Err(_) => CommandOutcome::reply(locale.t("commands.coding.ci.timeout", &[])),
    }
}
