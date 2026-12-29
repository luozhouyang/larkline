use std::time::Duration;

use super::git::git_output;
use super::*;
pub(crate) async fn handle_pr(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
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
    let remote = git_output(&cwd, &["remote"]).await.unwrap_or_default();
    if args.trim().is_empty() {
        let mut lines = vec![
            format!("PR · branch `{branch}`"),
            format!(
                "remotes: {}",
                if remote.is_empty() { "(none)" } else { &remote }
            ),
            "用法：`/pr create [title]`、`/pr view`、`/ci`".to_string(),
        ];
        if remote.trim().is_empty() {
            lines.push("没有配置 git remote，无法创建或查看 PR。".to_string());
        } else {
            lines.push(
                "可在工作机运行 `gh pr view` / `gh pr create`，或使用 `/pr create <title>`。"
                    .to_string(),
            );
        }
        return CommandOutcome::reply(lines.join("\n"));
    }
    if remote.trim().is_empty() {
        return CommandOutcome::reply("没有配置 git remote，无法执行 PR 操作。");
    }
    let gh_available = tokio::process::Command::new("gh")
        .arg("--version")
        .output()
        .await
        .map(|out| out.status.success())
        .unwrap_or(false);
    if !gh_available {
        return CommandOutcome::reply(
            "未找到 GitHub CLI `gh`；请在工作机安装并登录 `gh auth login`。",
        );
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
        _ => return CommandOutcome::reply("用法：`/pr create [title]` 或 `/pr view`"),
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
            CommandOutcome::reply(format!(
                "PR 结果：\n{}",
                truncate_output(text.trim(), OUTPUT_LIMIT).0
            ))
        }
        Ok(Ok(output)) => CommandOutcome::reply(format!(
            "PR 命令失败：{}",
            truncate_output(String::from_utf8_lossy(&output.stderr).trim(), OUTPUT_LIMIT).0
        )),
        Ok(Err(error)) => CommandOutcome::reply(format!("PR 命令启动失败：{error}")),
        Err(_) => CommandOutcome::reply("PR 命令超时。"),
    }
}
