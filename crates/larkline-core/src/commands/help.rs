//! Data for the rendered `/help` command card.
//!
//! Keeping the command catalog as structured entries lets the platform
//! renderer show compact collapsible sections instead of a single long text
//! wall, while the plain-text fallback stays short.

use larkline_i18n::Localizer;

use larkline_contract::presentation::cards::{HelpCardEntry, HelpCardInput, HelpCardSection};

/// Locale key for the plain-text fallback used when the help card cannot be
/// sent.
pub(crate) const HELP_FALLBACK_KEY: &str = "help.fallback";

fn entry(
    locale: Localizer,
    command: &str,
    usage_key: &str,
    description_key: &str,
) -> HelpCardEntry {
    HelpCardEntry {
        command: command.to_string(),
        usage: locale.t(usage_key, &[]),
        description: locale.t(description_key, &[]),
    }
}

/// Structured command reference used by `/help`.
pub(crate) fn help_card_input(locale: Localizer) -> HelpCardInput {
    HelpCardInput {
        title: locale.t("help.title", &[]),
        subtitle: locale.t("help.subtitle", &[]),
        sections: vec![
            HelpCardSection {
                title: locale.t("help.section.common.title", &[]),
                icon: "list_outlined".to_string(),
                expanded: true,
                entries: vec![
                    entry(
                        locale,
                        "/new",
                        "help.entry.new.usage",
                        "help.entry.new.description",
                    ),
                    entry(
                        locale,
                        "/clear",
                        "help.entry.clear.usage",
                        "help.entry.clear.description",
                    ),
                    entry(
                        locale,
                        "/session",
                        "help.entry.session.usage",
                        "help.entry.session.description",
                    ),
                    entry(
                        locale,
                        "/resume",
                        "help.entry.resume.usage",
                        "help.entry.resume.description",
                    ),
                    entry(
                        locale,
                        "/status",
                        "help.entry.status.usage",
                        "help.entry.status.description",
                    ),
                    entry(
                        locale,
                        "/stop",
                        "help.entry.stop.usage",
                        "help.entry.stop.description",
                    ),
                    entry(
                        locale,
                        "/model",
                        "help.entry.model.usage",
                        "help.entry.model.description",
                    ),
                    entry(
                        locale,
                        "/effort",
                        "help.entry.effort.usage",
                        "help.entry.effort.description",
                    ),
                    entry(
                        locale,
                        "/context",
                        "help.entry.context.usage",
                        "help.entry.context.description",
                    ),
                    entry(
                        locale,
                        "/usage",
                        "help.entry.usage.usage",
                        "help.entry.usage.description",
                    ),
                    entry(
                        locale,
                        "/compact",
                        "help.entry.compact.usage",
                        "help.entry.compact.description",
                    ),
                    entry(
                        locale,
                        "/plan",
                        "help.entry.plan.usage",
                        "help.entry.plan.description",
                    ),
                ],
            },
            HelpCardSection {
                title: locale.t("help.section.sessions.title", &[]),
                icon: "folder_outlined".to_string(),
                expanded: false,
                entries: vec![
                    entry(
                        locale,
                        "/new chat",
                        "help.entry.new_chat.usage",
                        "help.entry.new_chat.description",
                    ),
                    entry(
                        locale,
                        "/cd",
                        "help.entry.cd.usage",
                        "help.entry.cd.description",
                    ),
                    entry(
                        locale,
                        "/pwd",
                        "help.entry.pwd.usage",
                        "help.entry.pwd.description",
                    ),
                    entry(
                        locale,
                        "/ws",
                        "help.entry.ws.usage",
                        "help.entry.ws.description",
                    ),
                    entry(
                        locale,
                        "/timeout",
                        "help.entry.timeout.usage",
                        "help.entry.timeout.description",
                    ),
                    entry(
                        locale,
                        "/export",
                        "help.entry.export.usage",
                        "help.entry.export.description",
                    ),
                    entry(
                        locale,
                        "/fork",
                        "help.entry.fork.usage",
                        "help.entry.fork.description",
                    ),
                    entry(
                        locale,
                        "/undo",
                        "help.entry.undo.usage",
                        "help.entry.undo.description",
                    ),
                ],
            },
            HelpCardSection {
                title: locale.t("help.section.agents.title", &[]),
                icon: "robot_outlined".to_string(),
                expanded: false,
                entries: vec![
                    entry(
                        locale,
                        "/agent",
                        "help.entry.agent.usage",
                        "help.entry.agent.description",
                    ),
                    entry(
                        locale,
                        "/task",
                        "help.entry.task.usage",
                        "help.entry.task.description",
                    ),
                    entry(
                        locale,
                        "/ps",
                        "help.entry.ps.usage",
                        "help.entry.ps.description",
                    ),
                    entry(
                        locale,
                        "/agents",
                        "help.entry.agents.usage",
                        "help.entry.agents.description",
                    ),
                ],
            },
            HelpCardSection {
                title: locale.t("help.section.development.title", &[]),
                icon: "code_outlined".to_string(),
                expanded: false,
                entries: vec![
                    entry(
                        locale,
                        "/project",
                        "help.entry.project.usage",
                        "help.entry.project.description",
                    ),
                    entry(
                        locale,
                        "/diff",
                        "help.entry.diff.usage",
                        "help.entry.diff.description",
                    ),
                    entry(
                        locale,
                        "/review",
                        "help.entry.review.usage",
                        "help.entry.review.description",
                    ),
                    entry(
                        locale,
                        "/init",
                        "help.entry.init.usage",
                        "help.entry.init.description",
                    ),
                    entry(
                        locale,
                        "/test",
                        "help.entry.test.usage",
                        "help.entry.test.description",
                    ),
                    entry(
                        locale,
                        "/build",
                        "help.entry.build.usage",
                        "help.entry.build.description",
                    ),
                    entry(
                        locale,
                        "/lint",
                        "help.entry.lint.usage",
                        "help.entry.lint.description",
                    ),
                    entry(
                        locale,
                        "/pr",
                        "help.entry.pr.usage",
                        "help.entry.pr.description",
                    ),
                    entry(
                        locale,
                        "/ci",
                        "help.entry.ci.usage",
                        "help.entry.ci.description",
                    ),
                ],
            },
            HelpCardSection {
                title: locale.t("help.section.admin.title", &[]),
                icon: "setting_outlined".to_string(),
                expanded: false,
                entries: vec![
                    entry(
                        locale,
                        "/config",
                        "help.entry.config.usage",
                        "help.entry.config.description",
                    ),
                    entry(
                        locale,
                        "/lang",
                        "help.entry.lang.usage",
                        "help.entry.lang.description",
                    ),
                    entry(
                        locale,
                        "/permissions",
                        "help.entry.permissions.usage",
                        "help.entry.permissions.description",
                    ),
                    entry(
                        locale,
                        "/mcp",
                        "help.entry.mcp.usage",
                        "help.entry.mcp.description",
                    ),
                    entry(
                        locale,
                        "/skills",
                        "help.entry.skills.usage",
                        "help.entry.skills.description",
                    ),
                    entry(
                        locale,
                        "/memory",
                        "help.entry.memory.usage",
                        "help.entry.memory.description",
                    ),
                    entry(
                        locale,
                        "/doctor",
                        "help.entry.doctor.usage",
                        "help.entry.doctor.description",
                    ),
                    entry(
                        locale,
                        "/account",
                        "help.entry.account.usage",
                        "help.entry.account.description",
                    ),
                    entry(
                        locale,
                        "/doc",
                        "help.entry.doc.usage",
                        "help.entry.doc.description",
                    ),
                    entry(
                        locale,
                        "/meeting",
                        "help.entry.meeting.usage",
                        "help.entry.meeting.description",
                    ),
                    entry(
                        locale,
                        "/exit",
                        "help.entry.exit.usage",
                        "help.entry.exit.description",
                    ),
                    entry(
                        locale,
                        "/reconnect",
                        "help.entry.reconnect.usage",
                        "help.entry.reconnect.description",
                    ),
                    entry(
                        locale,
                        "/invite",
                        "help.entry.invite.usage",
                        "help.entry.invite.description",
                    ),
                    entry(
                        locale,
                        "/remove",
                        "help.entry.remove.usage",
                        "help.entry.remove.description",
                    ),
                    entry(
                        locale,
                        "/help",
                        "help.entry.help.usage",
                        "help.entry.help.description",
                    ),
                ],
            },
        ],
        notes: vec![
            locale.t("help.notes.opencode", &[]),
            locale.t("help.notes.slash_forwarding", &[]),
        ],
        locale,
    }
}
