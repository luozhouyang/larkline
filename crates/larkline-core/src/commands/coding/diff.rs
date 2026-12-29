use super::git::git_output;
use super::*;
use larkline_contract::presentation::cards::PanelCardInput;
pub(crate) async fn handle_diff(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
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
        format!("Diff review · `{branch}`"),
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
        lines.push(locale.t("commands.coding.diff.no_unstaged", &[]));
    } else {
        let (shown, truncated) = truncate_output(&diff, DIFF_LIMIT);
        lines.push("diff:".to_string());
        lines.push(format!("```diff\n{shown}\n```"));
        if truncated {
            lines.push(locale.t("commands.coding.diff.truncated_note", &[]));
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
