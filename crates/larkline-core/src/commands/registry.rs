//! Single command metadata registry.
//!
//! Every chat command's canonical name, aliases, admin gate, pending-queue
//! policy, card title and help entry are declared here. Dispatch, routing,
//! `/help` and card rendering all read this table instead of maintaining
//! parallel lists.

use super::agent::{AgentCommand, parse_agent};
use super::session::{SessionCommand, parse_session};

/// Help-card category for a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandCategory {
    Common,
    Sessions,
    Agents,
    Development,
    Admin,
}

impl CommandCategory {
    pub const ALL: [Self; 5] = [
        Self::Common,
        Self::Sessions,
        Self::Agents,
        Self::Development,
        Self::Admin,
    ];

    pub fn section_title_key(self) -> &'static str {
        match self {
            Self::Common => "help.section.common.title",
            Self::Sessions => "help.section.sessions.title",
            Self::Agents => "help.section.agents.title",
            Self::Development => "help.section.development.title",
            Self::Admin => "help.section.admin.title",
        }
    }

    pub fn section_icon(self) -> &'static str {
        match self {
            Self::Common => "list_outlined",
            Self::Sessions => "folder_outlined",
            Self::Agents => "robot_outlined",
            Self::Development => "code_outlined",
            Self::Admin => "setting_outlined",
        }
    }

    pub fn expanded(self) -> bool {
        self == Self::Common
    }
}

/// Whether the dispatcher gates a command before its handler runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminGate {
    /// Any admitted user.
    Never,
    /// Always admin-only.
    Always,
    /// Handler checks a subcommand/target (for example `/agent use`).
    Conditional,
}

/// Pending-queue behaviour while a run is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingPolicy {
    Never,
    Always,
    SessionReadOnly,
    AgentReadOnly,
    TaskQuery,
    PlanReadOnly,
}

/// Optional `/help` entry for a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelpEntrySpec {
    /// Display spelling in the help card (defaults to `name`).
    pub display: Option<&'static str>,
    /// Locale key stem, e.g. `new` for `help.entry.new.*`.
    pub key: &'static str,
}

impl HelpEntrySpec {
    pub const fn new(key: &'static str) -> Self {
        Self { display: None, key }
    }

    pub const fn display(display: &'static str, key: &'static str) -> Self {
        Self {
            display: Some(display),
            key,
        }
    }

    pub fn usage_key(self) -> String {
        format!("help.entry.{}.usage", self.key)
    }

    pub fn description_key(self) -> String {
        format!("help.entry.{}.description", self.key)
    }
}

/// One command declaration.
#[derive(Debug, Clone, Copy)]
pub struct CommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub category: CommandCategory,
    pub admin: AdminGate,
    pub pending: PendingPolicy,
    pub card_title_key: &'static str,
    pub help: Option<HelpEntrySpec>,
}

macro_rules! spec {
    ($name:literal, $aliases:expr, $category:ident, $admin:ident, $pending:ident, $card:literal, $help:expr) => {
        CommandSpec {
            name: $name,
            aliases: $aliases,
            category: CommandCategory::$category,
            admin: AdminGate::$admin,
            pending: PendingPolicy::$pending,
            card_title_key: $card,
            help: $help,
        }
    };
}

/// Complete ordered command table. Order drives `/help` entry order.
pub static COMMANDS: &[CommandSpec] = &[
    // Common
    spec!(
        "/new",
        &[],
        Common,
        Never,
        Never,
        "commands.card_title.new",
        Some(HelpEntrySpec::new("new"))
    ),
    spec!(
        "/clear",
        &["/reset"],
        Common,
        Never,
        Never,
        "commands.card_title.clear",
        Some(HelpEntrySpec::new("clear"))
    ),
    spec!(
        "/session",
        &[],
        Common,
        Conditional,
        SessionReadOnly,
        "commands.card_title.session",
        Some(HelpEntrySpec::new("session"))
    ),
    spec!(
        "/resume",
        &[],
        Common,
        Never,
        Always,
        "commands.card_title.resume",
        Some(HelpEntrySpec::new("resume"))
    ),
    spec!(
        "/sessions",
        &[],
        Common,
        Never,
        Always,
        "commands.card_title.resume",
        Some(HelpEntrySpec::new("sessions"))
    ),
    spec!(
        "/continue",
        &[],
        Common,
        Never,
        Never,
        "commands.card_title.resume",
        Some(HelpEntrySpec::new("continue"))
    ),
    spec!(
        "/rename",
        &["/title"],
        Common,
        Never,
        Always,
        "commands.card_title.rename",
        Some(HelpEntrySpec::new("rename"))
    ),
    spec!(
        "/delete",
        &[],
        Common,
        Never,
        Never,
        "commands.card_title.delete",
        Some(HelpEntrySpec::new("delete"))
    ),
    spec!(
        "/status",
        &[],
        Common,
        Never,
        Never,
        "commands.card_title.status",
        Some(HelpEntrySpec::new("status"))
    ),
    spec!(
        "/stop",
        &[],
        Common,
        Conditional,
        Never,
        "commands.card_title.stop",
        Some(HelpEntrySpec::new("stop"))
    ),
    spec!(
        "/model",
        &["/models"],
        Common,
        Conditional,
        Always,
        "commands.card_title.model",
        Some(HelpEntrySpec::new("model"))
    ),
    spec!(
        "/effort",
        &[],
        Common,
        Conditional,
        Always,
        "commands.card_title.effort",
        Some(HelpEntrySpec::new("effort"))
    ),
    spec!(
        "/context",
        &[],
        Common,
        Never,
        Always,
        "commands.card_title.context",
        Some(HelpEntrySpec::new("context"))
    ),
    spec!(
        "/usage",
        &["/cost", "/stats"],
        Common,
        Never,
        Always,
        "commands.card_title.usage",
        Some(HelpEntrySpec::new("usage"))
    ),
    spec!(
        "/compact",
        &["/compress", "/summarize"],
        Common,
        Never,
        Always,
        "commands.card_title.compact",
        Some(HelpEntrySpec::new("compact"))
    ),
    spec!(
        "/plan",
        &[],
        Common,
        Conditional,
        PlanReadOnly,
        "commands.card_title.plan",
        Some(HelpEntrySpec::new("plan"))
    ),
    spec!(
        "/approvals",
        &["/approval-mode"],
        Common,
        Conditional,
        Always,
        "commands.card_title.approvals",
        Some(HelpEntrySpec::new("approvals"))
    ),
    spec!(
        "/undo",
        &[],
        Common,
        Never,
        Never,
        "commands.card_title.undo",
        Some(HelpEntrySpec::new("undo"))
    ),
    spec!(
        "/redo",
        &[],
        Common,
        Never,
        Never,
        "commands.card_title.redo",
        Some(HelpEntrySpec::new("redo"))
    ),
    spec!(
        "/rewind",
        &["/restore"],
        Common,
        Never,
        Never,
        "commands.card_title.rewind",
        Some(HelpEntrySpec::new("rewind"))
    ),
    spec!(
        "/commands",
        &[],
        Common,
        Never,
        Always,
        "commands.card_title.commands",
        Some(HelpEntrySpec::new("commands"))
    ),
    spec!(
        "/native",
        &[],
        Common,
        Never,
        Never,
        "commands.card_title.native",
        Some(HelpEntrySpec::new("native"))
    ),
    // Sessions & directories
    spec!(
        "/cd",
        &[],
        Sessions,
        Always,
        Never,
        "commands.card_title.cd",
        Some(HelpEntrySpec::new("cd"))
    ),
    spec!(
        "/pwd",
        &[],
        Sessions,
        Never,
        Never,
        "commands.card_title.pwd",
        Some(HelpEntrySpec::new("pwd"))
    ),
    spec!(
        "/ws",
        &["/work"],
        Sessions,
        Always,
        Never,
        "commands.card_title.ws",
        Some(HelpEntrySpec::new("ws"))
    ),
    spec!(
        "/timeout",
        &[],
        Sessions,
        Conditional,
        Never,
        "commands.card_title.timeout",
        Some(HelpEntrySpec::new("timeout"))
    ),
    spec!(
        "/export",
        &[],
        Sessions,
        Never,
        Always,
        "commands.card_title.export",
        Some(HelpEntrySpec::new("export"))
    ),
    spec!(
        "/fork",
        &["/branch"],
        Sessions,
        Never,
        Never,
        "commands.card_title.fork",
        Some(HelpEntrySpec::new("fork"))
    ),
    // Agents & tasks
    spec!(
        "/agent",
        &[],
        Agents,
        Conditional,
        AgentReadOnly,
        "commands.card_title.agent",
        Some(HelpEntrySpec::new("agent"))
    ),
    spec!(
        "/providers",
        &[],
        Agents,
        Never,
        Always,
        "commands.card_title.providers",
        Some(HelpEntrySpec::new("providers"))
    ),
    spec!(
        "/agents",
        &[],
        Agents,
        Never,
        Always,
        "commands.card_title.agents",
        Some(HelpEntrySpec::new("agents"))
    ),
    spec!(
        "/tools",
        &[],
        Agents,
        Never,
        Always,
        "commands.card_title.tools",
        Some(HelpEntrySpec::new("tools"))
    ),
    spec!(
        "/task",
        &["/tasks"],
        Agents,
        Never,
        TaskQuery,
        "commands.card_title.task",
        Some(HelpEntrySpec::new("task"))
    ),
    spec!(
        "/ps",
        &[],
        Agents,
        Always,
        Never,
        "commands.card_title.ps",
        Some(HelpEntrySpec::new("ps"))
    ),
    // Development
    spec!(
        "/project",
        &[],
        Development,
        Never,
        Always,
        "commands.card_title.project",
        Some(HelpEntrySpec::new("project"))
    ),
    spec!(
        "/diff",
        &[],
        Development,
        Never,
        Always,
        "commands.card_title.diff",
        Some(HelpEntrySpec::new("diff"))
    ),
    spec!(
        "/review",
        &["/code-review"],
        Development,
        Never,
        Never,
        "commands.card_title.review",
        Some(HelpEntrySpec::new("review"))
    ),
    spec!(
        "/security-review",
        &[],
        Development,
        Never,
        Never,
        "commands.card_title.review",
        None
    ),
    spec!(
        "/init",
        &[],
        Development,
        Conditional,
        Never,
        "commands.card_title.init",
        Some(HelpEntrySpec::new("init"))
    ),
    spec!(
        "/test",
        &[],
        Development,
        Never,
        Always,
        "commands.card_title.test",
        Some(HelpEntrySpec::new("test"))
    ),
    spec!(
        "/build",
        &[],
        Development,
        Never,
        Always,
        "commands.card_title.build",
        Some(HelpEntrySpec::new("build"))
    ),
    spec!(
        "/lint",
        &[],
        Development,
        Never,
        Always,
        "commands.card_title.lint",
        Some(HelpEntrySpec::new("lint"))
    ),
    spec!(
        "/commit",
        &[],
        Development,
        Always,
        Never,
        "commands.card_title.commit",
        Some(HelpEntrySpec::new("commit"))
    ),
    spec!(
        "/pr",
        &[],
        Development,
        Conditional,
        Always,
        "commands.card_title.pr",
        Some(HelpEntrySpec::new("pr"))
    ),
    spec!(
        "/ci",
        &[],
        Development,
        Never,
        Always,
        "commands.card_title.ci",
        Some(HelpEntrySpec::new("ci"))
    ),
    // Admin / settings
    spec!(
        "/config",
        &[],
        Admin,
        Conditional,
        Never,
        "commands.card_title.config",
        Some(HelpEntrySpec::new("config"))
    ),
    spec!(
        "/lang",
        &["/language"],
        Admin,
        Never,
        Always,
        "commands.card_title.lang",
        Some(HelpEntrySpec::new("lang"))
    ),
    spec!(
        "/permissions",
        &[],
        Admin,
        Conditional,
        Always,
        "commands.card_title.permissions",
        Some(HelpEntrySpec::new("permissions"))
    ),
    spec!(
        "/mcp",
        &[],
        Admin,
        Never,
        Always,
        "commands.card_title.mcp",
        Some(HelpEntrySpec::new("mcp"))
    ),
    spec!(
        "/skills",
        &[],
        Admin,
        Never,
        Always,
        "commands.card_title.skills",
        Some(HelpEntrySpec::new("skills"))
    ),
    spec!(
        "/memory",
        &[],
        Admin,
        Never,
        Always,
        "commands.card_title.memory",
        Some(HelpEntrySpec::new("memory"))
    ),
    spec!(
        "/doctor",
        &[],
        Admin,
        Always,
        Never,
        "commands.card_title.doctor",
        Some(HelpEntrySpec::new("doctor"))
    ),
    spec!(
        "/account",
        &[],
        Admin,
        Always,
        Never,
        "commands.card_title.account",
        Some(HelpEntrySpec::new("account"))
    ),
    spec!(
        "/doc",
        &[],
        Admin,
        Never,
        Never,
        "commands.card_title.doc",
        Some(HelpEntrySpec::new("doc"))
    ),
    spec!(
        "/meeting",
        &[],
        Admin,
        Conditional,
        Never,
        "commands.card_title.meeting",
        Some(HelpEntrySpec::new("meeting"))
    ),
    spec!(
        "/exit",
        &[],
        Admin,
        Always,
        Never,
        "commands.card_title.exit",
        Some(HelpEntrySpec::new("exit"))
    ),
    spec!(
        "/reconnect",
        &[],
        Admin,
        Always,
        Never,
        "commands.card_title.reconnect",
        Some(HelpEntrySpec::new("reconnect"))
    ),
    spec!(
        "/invite",
        &[],
        Admin,
        Always,
        Never,
        "commands.card_title.invite",
        Some(HelpEntrySpec::new("invite"))
    ),
    spec!(
        "/remove",
        &[],
        Admin,
        Always,
        Never,
        "commands.card_title.invite",
        Some(HelpEntrySpec::new("remove"))
    ),
    spec!(
        "/help",
        &[],
        Admin,
        Never,
        Never,
        "commands.card_title.help",
        Some(HelpEntrySpec::new("help"))
    ),
];

/// Look up a command by canonical name or alias.
pub fn find(command: &str) -> Option<&'static CommandSpec> {
    let command = command.trim();
    if command.is_empty() {
        return None;
    }
    COMMANDS
        .iter()
        .find(|spec| spec.name == command || spec.aliases.contains(&command))
}

/// Canonical spelling for a command; unknown commands are returned unchanged.
pub fn canonical(command: &str) -> &str {
    find(command).map(|spec| spec.name).unwrap_or(command)
}

pub fn is_owned(command: &str) -> bool {
    find(command).is_some()
}

pub fn is_unconditional_admin(command: &str) -> bool {
    find(command).is_some_and(|spec| spec.admin == AdminGate::Always)
}

pub fn card_title_key(command: &str) -> &'static str {
    find(command)
        .map(|spec| spec.card_title_key)
        .unwrap_or("commands.card_title.default")
}

pub fn preserves_pending(command: &str, args: &str) -> bool {
    let Some(spec) = find(command) else {
        return false;
    };
    match spec.pending {
        PendingPolicy::Never => false,
        PendingPolicy::Always => true,
        PendingPolicy::SessionReadOnly => matches!(
            parse_session(args),
            SessionCommand::Show
                | SessionCommand::Model(_)
                | SessionCommand::Effort(_)
                | SessionCommand::Usage
        ),
        PendingPolicy::AgentReadOnly => !matches!(parse_agent(args), AgentCommand::Use(_)),
        PendingPolicy::TaskQuery => {
            let trimmed = args.trim();
            trimmed.is_empty()
                || trimmed == "list"
                || trimmed.starts_with("show ")
                || trimmed.starts_with("cancel ")
                || trimmed.starts_with("retry ")
        }
        PendingPolicy::PlanReadOnly => {
            args.trim().is_empty() || args.trim().eq_ignore_ascii_case("show")
        }
    }
}

/// Help entries in registry order, grouped by category.
pub fn help_entries(
    category: CommandCategory,
) -> impl Iterator<Item = (&'static CommandSpec, HelpEntrySpec)> {
    COMMANDS.iter().filter_map(move |spec| {
        if spec.category != category {
            return None;
        }
        spec.help.map(|help| (spec, help))
    })
}
