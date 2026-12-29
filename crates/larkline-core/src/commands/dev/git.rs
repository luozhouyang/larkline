use super::tools::detect_tool_command;
use super::truncate_output;
use super::*;

pub(super) async fn git_output(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = tokio::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .await
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("git {} failed with {}", args.join(" "), output.status)
        } else {
            stderr
        })
    }
}

pub(crate) async fn project_status_lines(cwd: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    match git_output(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).await {
        Ok(branch) => lines.push(format!("git branch: {branch}")),
        Err(_) => lines.push("git: unavailable or not a repository".to_string()),
    }
    if let Ok(root) = git_output(cwd, &["rev-parse", "--show-toplevel"]).await {
        lines.push(format!("git root: {root}"));
    }
    if let Ok(status) = git_output(cwd, &["status", "--short"]).await {
        let changed = status.lines().count();
        lines.push(format!("changed files: {changed}"));
    }
    let mut markers = Vec::new();
    for marker in [
        "AGENTS.md",
        "Cargo.toml",
        "package.json",
        "pyproject.toml",
        "go.mod",
    ] {
        if cwd.join(marker).exists() {
            markers.push(marker);
        }
    }
    if !markers.is_empty() {
        lines.push(format!("project markers: {}", markers.join(", ")));
    }
    if let Some((program, args)) = detect_tool_command("test", cwd).await {
        lines.push(format!("test command: {program} {}", args.join(" ")));
    }
    lines
}

pub(super) async fn handle_project(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let mut lines = vec![format!("📁 项目上下文：`{}`", effective.cwd.display())];
    lines.extend(project_status_lines(&effective.cwd).await);
    let reply = lines.join("\n");
    let locale = bridge.display_locale_for_scope(&scope).await;
    let localized = larkline_i18n::translate_text(locale, &reply);
    let card = bridge.cards.panel_card(&PanelCardInput {
        locale,
        title: "项目上下文",
        markdown: &localized,
        buttons: &[],
    });
    CommandOutcome::reply(reply).with_card(card)
}

pub(super) async fn handle_diff(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.display_locale_for_scope(&scope).await;
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd = effective.cwd;
    let branch = git_output(&cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
        .await
        .unwrap_or_else(|_| "(not a git repository)".to_string());
    let status = git_output(&cwd, &["status", "--short"])
        .await
        .unwrap_or_default();
    let stat = git_output(&cwd, &["diff", "--stat"])
        .await
        .unwrap_or_default();
    let cached = git_output(&cwd, &["diff", "--cached", "--stat"])
        .await
        .unwrap_or_default();
    let diff = git_output(&cwd, &["diff"]).await.unwrap_or_default();
    let mut lines = vec![
        format!("🔍 Diff review · `{branch}`"),
        format!("cwd: `{}`", cwd.display()),
    ];
    if !status.is_empty() {
        lines.push("status:".to_string());
        lines.push(format!("```\n{status}\n```"));
    }
    if !stat.is_empty() {
        lines.push("unstaged:".to_string());
        lines.push(format!("```\n{stat}\n```"));
    }
    if !cached.is_empty() {
        lines.push("staged:".to_string());
        lines.push(format!("```\n{cached}\n```"));
    }
    if diff.trim().is_empty() {
        lines.push(larkline_i18n::translate_text(locale, "没有未暂存的 diff。"));
    } else {
        let (shown, truncated) = truncate_output(&diff, DIFF_LIMIT);
        lines.push("diff:".to_string());
        lines.push(format!("```diff\n{shown}\n```"));
        if truncated {
            lines.push(larkline_i18n::translate_text(
                locale,
                "（diff 较长，已截断；完整内容请在工作机运行 `git diff`。）",
            ));
        }
    }
    if !diff.trim().is_empty() {
        let _ = bridge
            .transport
            .send_file(
                &message.chat_id.0,
                "larkline.diff".to_string(),
                diff.clone().into_bytes(),
            )
            .await;
    }
    let reply = lines.join("\n");
    let card = bridge.cards.panel_card(&PanelCardInput {
        locale,
        title: "Diff review",
        markdown: &reply,
        buttons: &[],
    });
    CommandOutcome::reply(reply).with_card(card)
}

pub(super) async fn handle_pr(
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

pub(super) async fn handle_ci(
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
