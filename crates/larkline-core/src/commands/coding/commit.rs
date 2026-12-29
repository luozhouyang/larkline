use super::git::git_output;
use super::*;
use std::time::Duration;

pub(crate) async fn handle_commit(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return CommandOutcome::reply(locale.t("commands.coding.commit.usage", &[]));
    }
    if trimmed.eq_ignore_ascii_case("cancel") {
        let removed = bridge
            .commit_drafts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&scope)
            .is_some();
        return CommandOutcome::reply(if removed {
            locale.t("commands.coding.commit.cancelled", &[])
        } else {
            locale.t("commands.coding.commit.no_draft", &[])
        });
    }
    if trimmed.eq_ignore_ascii_case("confirm") {
        let Some(git_message) = bridge
            .commit_drafts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&scope)
        else {
            return CommandOutcome::reply(locale.t("commands.coding.commit.no_draft", &[]));
        };
        let effective = bridge.resolve_effective_settings(&scope, false).await;
        let output = tokio::time::timeout(
            Duration::from_secs(60),
            tokio::process::Command::new("git")
                .args(["commit", "-m", &git_message])
                .current_dir(&effective.cwd)
                .output(),
        )
        .await;
        return match output {
            Ok(Ok(output)) if output.status.success() => CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.coding.commit.committed",
                output =
                    truncate_output(String::from_utf8_lossy(&output.stdout).trim(), OUTPUT_LIMIT).0
            )),
            Ok(Ok(output)) => CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.coding.commit.failed",
                output =
                    truncate_output(String::from_utf8_lossy(&output.stderr).trim(), OUTPUT_LIMIT).0
            )),
            Ok(Err(error)) => CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.coding.commit.spawn_failed",
                error = error
            )),
            Err(_) => CommandOutcome::reply(locale.t("commands.coding.commit.timeout", &[])),
        };
    }
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let staged = match git_output(&effective.cwd, &["diff", "--cached", "--stat"]).await {
        Ok(value) => value,
        Err(error) => {
            return CommandOutcome::reply(larkline_i18n::tr!(
                locale,
                "commands.coding.commit.git_failed",
                error = error
            ));
        }
    };
    if staged.trim().is_empty() {
        return CommandOutcome::reply(locale.t("commands.coding.commit.nothing_staged", &[]));
    }
    bridge
        .commit_drafts
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(scope.clone(), trimmed.to_string());
    CommandOutcome::reply(larkline_i18n::tr!(
        locale,
        "commands.coding.commit.preview",
        message = trimmed,
        stat = truncate_output(staged.trim(), 4000).0
    ))
}
