use std::time::Duration;

use super::git::git_output;
use super::*;
pub(crate) async fn handle_ci(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd = effective.cwd;
    let branch = match git_output(&cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).await {
        Ok(branch) => branch,
        Err(error) => {
            return CommandOutcome::reply(format!("当前目录不是可用的 Git 仓库：{error}"));
        }
    };
    let gh_available = tokio::process::Command::new("gh")
        .arg("--version")
        .output()
        .await
        .map(|out| out.status.success())
        .unwrap_or(false);
    if !gh_available {
        return CommandOutcome::reply(
            "未找到 GitHub CLI `gh`，无法查看 CI 状态；请在工作机运行 `gh pr checks`。",
        );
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
        Ok(Err(error)) => CommandOutcome::reply(format!("CI 查询启动失败：{error}")),
        Err(_) => CommandOutcome::reply("CI 查询超时。"),
    }
}
