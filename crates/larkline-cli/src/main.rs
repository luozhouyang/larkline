//! larkline CLI entry point.
//!
//! Startup order matters:
//! 1. migrate the legacy `~/.lark-channel` directory before anything reads it;
//! 2. parse args (clap handles `--help` / `--version`);
//! 3. initialise tracing;
//! 4. run the requested command on a Tokio runtime.

use clap::Parser;
use larkline_cli::cli::{Cli, Commands};
use larkline_cli::commands;
use larkline_cli::context::AppContext;

fn main() -> anyhow::Result<()> {
    let _ = larkline_persistence::paths::migrate_legacy_home();

    let cli = Cli::parse();
    init_tracing(cli.verbose);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(dispatch(cli))
}

async fn dispatch(cli: Cli) -> anyhow::Result<()> {
    match &cli.command {
        Commands::Run(args) => commands::run::execute(&cli, args).await,
        Commands::Doctor(args) => {
            let strict = args.strict;
            let json = args.json;
            // Doctor runs bounded blocking work (ACP initialize probes, SQLite
            // checks) via a private runtime. Run it outside the async worker so
            // `block_on` does not panic inside the dispatch runtime.
            tokio::task::block_in_place(|| {
                let ctx = AppContext::load(&cli)?;
                commands::doctor::execute(&ctx, strict, json)
            })
        }
        Commands::Onboard(args) => commands::onboard::execute(&cli, args).await,
        Commands::Profile(args) => commands::profile::execute(&cli, args),
        Commands::Secrets(args) => commands::secrets::execute(&cli, args),
        Commands::Upgrade(args) => commands::upgrade::execute(args).await,
        Commands::Start => commands::service::start(&cli),
        Commands::Stop => commands::service::stop(&cli),
        Commands::Restart => commands::service::restart(&cli),
        Commands::Status => commands::service::status(&cli),
        Commands::Unregister => commands::service::unregister(&cli),
        Commands::Db(args) => commands::db::execute(&cli, &args.command).await,
        Commands::Task(args) => commands::task::execute(&cli, args).await,
        Commands::Ps => commands::ps::list(&cli),
        Commands::Kill { target } => commands::ps::kill(&cli, target),
    }
}

fn init_tracing(verbose: u8) {
    use tracing_subscriber::EnvFilter;

    let level = match verbose {
        0 => "warn",
        1 => "info",
        _ => "debug",
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}
