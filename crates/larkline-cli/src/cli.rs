//! Command line surface.
//!
//! Kept declarative: every command parses into a small struct, and the logic
//! lives in `commands/`. `larkline --help` is the user-facing contract.

use std::path::PathBuf;

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    name = "larkline",
    version = larkline_core::VERSION,
    about = "Bridge Feishu/Lark messenger with local CLI coding agents",
    long_about = None,
    propagate_version = true
)]
pub struct Cli {
    /// State directory (defaults to $LARKLINE_HOME or ~/.larkline).
    #[arg(long, global = true, env = "LARKLINE_HOME", hide_env_values = true)]
    pub home: Option<PathBuf>,

    /// Profile to operate on (defaults to the active profile).
    #[arg(long, global = true, env = "LARKLINE_PROFILE")]
    pub profile: Option<String>,

    /// Increase log verbosity (-v, -vv).
    #[arg(short, long, global = true, action = ArgAction::Count)]
    pub verbose: u8,

    /// Display language (zh or en); overrides the profile setting.
    #[arg(long, global = true, value_name = "LOCALE")]
    pub lang: Option<String>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Run the bridge in the foreground.
    Run(RunArgs),
    /// Check config, credentials, keystore and agent binaries.
    Doctor(DoctorArgs),
    /// Create a profile by scanning a QR code (app registration device flow).
    Onboard(OnboardArgs),
    /// Manage profiles.
    Profile(ProfileArgs),
    /// Manage the encrypted secret keystore.
    Secrets(SecretsArgs),
    /// Upgrade the larkline binary (explicit; never automatic).
    Upgrade(UpgradeArgs),
    /// Install (if needed) and start the bridge as an OS-managed daemon.
    Start,
    /// Stop the OS-managed daemon and disable autostart.
    Stop,
    /// Restart the OS-managed daemon.
    Restart,
    /// Show OS service status (pid, last exit, log paths).
    Status,
    /// Remove the OS service registration.
    Unregister,
    /// Maintain the durable SQLite runtime database.
    Db(DbArgs),
    /// Plan and run subagent tasks through the unified driver runtime.
    Task(TaskArgs),
    /// List running bridge processes on this machine.
    Ps,
    /// Kill a running bridge process by short id or list index.
    Kill { target: String },
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Treat warnings as failures.
    #[arg(long)]
    pub strict: bool,
    /// Emit machine-readable JSON instead of text.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct TaskArgs {
    /// Goal or bullet-list plan for the subagent(s).
    #[arg(long)]
    pub prompt: String,
    /// Provider override (defaults to the profile default).
    #[arg(long)]
    pub agent: Option<String>,
    /// Workspace directory (defaults to the profile default workspace).
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    /// Isolate each task in a dedicated Git worktree.
    #[arg(long)]
    pub worktree: bool,
    /// Maximum number of planned tasks.
    #[arg(long, default_value_t = 8)]
    pub max_tasks: usize,
}

#[derive(Debug, Args)]
pub struct DbArgs {
    #[command(subcommand)]
    pub command: DbCommand,
}

#[derive(Debug, Subcommand)]
pub enum DbCommand {
    /// Import legacy file-backed profile/workspace/session state into SQLite.
    Import {
        /// Validate and print the plan without writing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove the SQLite database and fall back to untouched legacy files.
    Rollback,
    /// Inspect or repair outbox entries.
    Outbox {
        #[command(subcommand)]
        command: OutboxCommand,
    },
    /// Inspect and cancel pending interactions.
    Interactions {
        #[command(subcommand)]
        command: InteractionsCommand,
    },
    /// Prune expired terminal sessions and settled outbox audit rows.
    Cleanup {
        /// Print projected counts without deleting rows.
        #[arg(long)]
        dry_run: bool,
        /// Also delete turn/event/message/interaction audit rows for pruned sessions.
        #[arg(long)]
        delete_audit: bool,
        /// Run each profile's configured cleanup against its own database.
        #[arg(long)]
        all_profiles: bool,
    },
    /// Verify SQLite schema, quick_check and orphan audit references.
    Verify {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Repair missing indexes and orphan audit rows, then refresh planner statistics.
    Repair {
        /// Count repairs without mutating the database.
        #[arg(long)]
        dry_run: bool,
        /// Run VACUUM after a successful repair to reclaim free pages.
        #[arg(long)]
        vacuum: bool,
        /// Recreate missing tables/indexes from current DDL before repairing rows.
        #[arg(long)]
        recreate_missing: bool,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Inspect and reconcile durable turns, including parked Unknown turns.
    Turns {
        #[command(subcommand)]
        command: TurnsCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum TurnsCommand {
    /// List turns in one status, oldest first.
    List {
        /// Turn status: unknown, running, completed, failed, cancelled, interrupted.
        #[arg(long, default_value = "unknown")]
        status: String,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Show one durable turn by id.
    Show { id: String },
    /// Resolve an Unknown turn to a terminal outcome.
    Resolve {
        id: String,
        #[arg(long, value_enum)]
        outcome: TurnOutcome,
        /// Operator recorded in the reconciliation audit row.
        #[arg(long, default_value = "cli")]
        operator: String,
        /// Why this Unknown turn is being resolved.
        #[arg(long)]
        reason: String,
    },
    /// Show reconciliation audit rows for one turn.
    Audit { id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TurnOutcome {
    Failed,
    Abandoned,
    Reconciled,
}

#[derive(Debug, Subcommand)]
pub enum OutboxCommand {
    /// List outbox entries. Defaults to dead-letter entries for compatibility.
    List {
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Filter by status: pending, sending, retry, sent, dead_letter, or all.
        #[arg(long)]
        status: Option<String>,
    },
    /// Show one outbox entry with its payload.
    Show { id: String },
    /// Requeue one dead-letter entry for retry.
    Retry {
        id: String,
        #[arg(long, default_value = "cli")]
        operator: String,
        #[arg(long, default_value = "requeued dead-letter from CLI")]
        reason: String,
    },
    /// Delete one dead-letter entry, or all when no id is supplied.
    Purge {
        id: Option<String>,
        #[arg(long, default_value = "cli")]
        operator: String,
        #[arg(long, default_value = "purged dead-letter from CLI")]
        reason: String,
    },
    /// Show operator audit rows for one outbox entry.
    Audit { id: String },
}

#[derive(Debug, Subcommand)]
pub enum InteractionsCommand {
    /// List pending interactions (or history with --all/--status/--since).
    List {
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Include all statuses, newest request first.
        #[arg(long)]
        all: bool,
        /// Filter: pending, resolving, responded, cancelled, expired.
        #[arg(long)]
        status: Option<String>,
        /// Only interactions requested at/after this RFC3339 timestamp.
        #[arg(long)]
        since: Option<String>,
        /// Skip this many matching rows.
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// Show one interaction by id.
    Show { id: String },
    /// Cancel a pending interaction and return its waiting turn to Running.
    Cancel {
        id: String,
        #[arg(long, default_value = "cli")]
        operator: String,
        #[arg(long)]
        reason: String,
    },
    /// Show operator audit rows for one interaction.
    Audit { id: String },
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Working directory for the agent (defaults to the profile workspace).
    #[arg(long)]
    pub cwd: Option<PathBuf>,

    /// One-shot default agent override (defaults to the profile's configured agent).
    #[arg(long)]
    pub agent: Option<String>,

    /// Validate and print what would run, without connecting.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct ProfileArgs {
    #[command(subcommand)]
    pub command: ProfileCommand,
}

#[derive(Debug, Subcommand)]
pub enum ProfileCommand {
    /// List profiles.
    List,
    /// Create a profile and store its App Secret in the keystore.
    Create(CreateArgs),
    /// Set the active profile.
    Use { name: String },
    /// Delete a profile (keeps the encrypted secret unless --purge-secret).
    Remove {
        name: String,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        purge_secret: bool,
    },
    /// Print one profile as JSON.
    Show { name: Option<String> },
}

#[derive(Debug, Args)]
pub struct OnboardArgs {
    /// Profile name (defaults to a free name such as `bot`).
    #[arg(long)]
    pub name: Option<String>,

    #[arg(long, default_value = "claude")]
    pub agent: String,

    #[arg(long, value_enum, default_value_t = TenantArg::Feishu)]
    pub tenant: TenantArg,

    /// Create the profile without making it active.
    #[arg(long)]
    pub no_use: bool,
}

#[derive(Debug, Args)]
pub struct CreateArgs {
    pub name: String,

    #[arg(long, default_value = "claude")]
    pub agent: String,

    /// Feishu/Lark app id, e.g. cli_a1b2c3d4.
    #[arg(long)]
    pub app_id: String,

    /// App Secret; prompted for without echo when omitted.
    #[arg(long, hide_env_values = true)]
    pub app_secret: Option<String>,

    #[arg(long, value_enum, default_value_t = TenantArg::Feishu)]
    pub tenant: TenantArg,

    /// Create the profile without making it active.
    #[arg(long)]
    pub no_use: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum TenantArg {
    Feishu,
    Lark,
}

impl From<TenantArg> for larkline_core::TenantBrand {
    fn from(value: TenantArg) -> Self {
        match value {
            TenantArg::Feishu => larkline_core::TenantBrand::Feishu,
            TenantArg::Lark => larkline_core::TenantBrand::Lark,
        }
    }
}

#[derive(Debug, Args)]
pub struct SecretsArgs {
    #[command(subcommand)]
    pub command: SecretsCommand,
}

#[derive(Debug, Subcommand)]
pub enum SecretsCommand {
    /// Exec-provider protocol: JSON request on stdin, JSON response on stdout.
    Get,
    /// Encrypt and store a secret.
    Set {
        id: String,
        #[arg(long, hide_env_values = true)]
        value: Option<String>,
    },
    /// List secret ids (never values).
    List,
    /// Delete a secret.
    Remove { id: String },
}

#[derive(Debug, Args)]
pub struct UpgradeArgs {
    /// Only report whether a newer release exists.
    #[arg(long)]
    pub check: bool,

    /// Pin a specific version instead of the latest release.
    #[arg(long = "target-version")]
    pub target_version: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn builtin_agent_args_resolve_aliases_and_reject_unknown() {
        assert_eq!(
            crate::context::resolve_builtin_provider("claude-code").unwrap(),
            larkline_core::ProviderId::new("claude")
        );
        assert_eq!(
            crate::context::resolve_builtin_provider("opencode").unwrap(),
            larkline_core::ProviderId::new("opencode")
        );
        assert_eq!(
            crate::context::resolve_builtin_provider("qwen-code").unwrap(),
            larkline_core::ProviderId::new("qwen")
        );
        assert!(crate::context::resolve_builtin_provider("unknown").is_err());
    }

    #[test]
    fn run_accepts_opencode_agent_override_and_dry_run() {
        let cli = Cli::try_parse_from([
            "larkline",
            "run",
            "--dry-run",
            "--agent",
            "opencode",
            "--cwd",
            "/tmp/work",
        ])
        .expect("run args must parse");
        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        assert!(args.dry_run);
        assert_eq!(args.agent.as_deref(), Some("opencode"));
        assert_eq!(args.cwd.as_deref(), Some(std::path::Path::new("/tmp/work")));
    }

    #[test]
    fn run_without_agent_uses_profile_default() {
        let cli = Cli::try_parse_from(["larkline", "run", "--dry-run"]).unwrap();
        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        assert_eq!(args.agent, None);
    }

    #[test]
    fn profile_create_accepts_opencode() {
        let cli = Cli::try_parse_from([
            "larkline",
            "profile",
            "create",
            "demo",
            "--agent",
            "opencode",
            "--app-id",
            "cli_demo",
            "--app-secret",
            "secret",
        ])
        .expect("profile create args must parse");
        let Commands::Profile(profile_args) = cli.command else {
            panic!("expected profile command");
        };
        let ProfileCommand::Create(args) = profile_args.command else {
            panic!("expected profile create");
        };
        assert_eq!(args.agent, "opencode");
        assert_eq!(
            crate::context::resolve_builtin_provider(&args.agent).unwrap(),
            larkline_core::ProviderId::new("opencode")
        );
    }

    #[test]
    fn onboard_accepts_opencode() {
        let cli = Cli::try_parse_from([
            "larkline", "onboard", "--name", "demo", "--agent", "opencode",
        ])
        .expect("onboard args must parse");
        let Commands::Onboard(args) = cli.command else {
            panic!("expected onboard command");
        };
        assert_eq!(args.agent, "opencode");
    }

    #[test]
    fn db_import_dry_run_and_rollback_parse() {
        let cli = Cli::try_parse_from(["larkline", "db", "import", "--dry-run"]).unwrap();
        let Commands::Db(args) = cli.command else {
            panic!("expected db command");
        };
        assert!(matches!(args.command, DbCommand::Import { dry_run: true }));

        let cli = Cli::try_parse_from(["larkline", "db", "rollback"]).unwrap();
        let Commands::Db(args) = cli.command else {
            panic!("expected db command");
        };
        assert!(matches!(args.command, DbCommand::Rollback));
    }

    #[test]
    fn unknown_agent_is_rejected_by_resolution() {
        let cli = Cli::try_parse_from(["larkline", "run", "--agent", "unknown"]).unwrap();
        let Commands::Run(args) = cli.command else {
            panic!("expected run command");
        };
        assert_eq!(args.agent.as_deref(), Some("unknown"));
        assert!(crate::context::resolve_builtin_provider("unknown").is_err());
    }

    #[test]
    fn global_language_flag_parses_before_or_after_subcommand() {
        let before =
            Cli::try_parse_from(["larkline", "--lang", "en", "doctor"]).expect("lang before");
        assert_eq!(before.lang.as_deref(), Some("en"));
        let after =
            Cli::try_parse_from(["larkline", "doctor", "--lang", "zh"]).expect("lang after");
        assert_eq!(after.lang.as_deref(), Some("zh"));
    }
}
