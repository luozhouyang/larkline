//! `larkline profile` — profile lifecycle.

use std::io::Write as _;

use anyhow::{Context as _, bail};
use larkline_persistence::store::{
    create_profile, delete_profile, secret_key_for_app, set_active_profile, with_config_lock,
};

use crate::cli::{Cli, CreateArgs, ProfileArgs, ProfileCommand};
use crate::context::{AppContext, keystore_for, prompt_secret};

pub fn execute(cli: &Cli, args: &ProfileArgs) -> anyhow::Result<()> {
    let ctx = AppContext::load(cli)?;
    match &args.command {
        ProfileCommand::List => list(&ctx),
        ProfileCommand::Create(create_args) => create(&ctx, create_args),
        ProfileCommand::Use { name } => {
            with_config_lock(&ctx.config_file, |root| {
                set_active_profile(root, name)?;
                Ok(())
            })?;
            println!("active profile: {name}");
            Ok(())
        }
        ProfileCommand::Remove {
            name,
            yes,
            purge_secret,
        } => remove(&ctx, name, *yes, *purge_secret),
        ProfileCommand::Show { name } => show(&ctx, name.as_deref()),
    }
}

fn list(ctx: &AppContext) -> anyhow::Result<()> {
    if ctx.root.profiles.is_empty() {
        println!(
            "no profiles yet; create one with `larkline profile create <name> --app-id cli_xxx`"
        );
        return Ok(());
    }
    let active = ctx.profile_name();
    println!(
        "{:<3} {:<18} {:<8} {:<10} {:<24} {:<8} ENABLED",
        "", "NAME", "AGENT", "TENANT", "APP ID", "DEFAULT"
    );
    for (name, profile) in &ctx.root.profiles {
        let marker = if name == active { "*" } else { " " };
        let app_id = profile.app().map(|a| a.id.as_str()).unwrap_or("-");
        let tenant = profile
            .app()
            .map(|a| match a.tenant {
                larkline_core::TenantBrand::Feishu => "feishu",
                larkline_core::TenantBrand::Lark => "lark",
            })
            .unwrap_or("-");
        let enabled = profile
            .enabled_agents()
            .iter()
            .map(|agent| agent.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let enabled = if enabled.is_empty() {
            "-"
        } else {
            enabled.as_str()
        };
        println!(
            "{:<3} {:<18} {:<8} {:<10} {:<24} {:<8} {}",
            marker,
            name,
            profile.agent_kind.as_str(),
            tenant,
            app_id,
            profile.default_agent().as_str(),
            enabled
        );
    }
    Ok(())
}

/// New profiles keep the legacy `agentKind` field and explicitly enable every
/// known agent so multi-agent profiles are discoverable in config/show/list.
pub(crate) fn initialize_new_profile_agents(
    root: &mut larkline_core::RootConfig,
    name: &str,
) -> larkline_persistence::Result<()> {
    let profile = root.profiles.get_mut(name).ok_or_else(|| {
        larkline_persistence::CoreError::Message(format!("profile {name} missing after creation"))
    })?;
    let selected = profile.agent_kind;
    let mut enabled = larkline_core::provider_catalog::default_enabled_ids();
    if !enabled.contains(&selected) {
        enabled.push(selected);
    }
    profile.agents = Some(larkline_core::AgentsConfig {
        enabled: Some(enabled),
        binaries: None,
        ..Default::default()
    });
    Ok(())
}

fn create(ctx: &AppContext, args: &CreateArgs) -> anyhow::Result<()> {
    let selected = crate::context::resolve_builtin_provider(&args.agent)?;
    let name = args.name.trim();
    let app_id = args.app_id.trim();
    if app_id.is_empty() {
        bail!("--app-id must not be empty");
    }
    if ctx.root.profiles.contains_key(name) {
        bail!("profile {name} already exists");
    }

    let secret = match args.app_secret.as_ref().map(|s| s.trim()) {
        Some(value) if !value.is_empty() => value.to_string(),
        _ => prompt_secret(format!("App Secret for {app_id}: "))?,
    };

    // The wrapper keeps lark-cli's exec-provider audit happy and is stable
    // across upgrades (it points at this binary, not at a temp path).
    let binary = std::env::current_exe().context("cannot resolve current executable")?;
    let wrapper =
        larkline_persistence::store::ensure_secrets_getter_wrapper(&ctx.root_dir, &binary)?;

    // Write the secret first: a config that points at a missing secret is
    // worse than an orphaned secret.
    let keystore = keystore_for(&ctx.root_dir, name)?;
    keystore.set(&secret_key_for_app(app_id), &secret)?;

    with_config_lock(&ctx.config_file, |root| {
        create_profile(root, name, selected, app_id, args.tenant.into(), &wrapper)?;
        initialize_new_profile_agents(root, name)?;
        if !args.no_use {
            set_active_profile(root, name)?;
        }
        Ok(())
    })?;

    std::fs::create_dir_all(ctx.root_dir.join("profiles").join(name))?;
    println!(
        "created profile {name} ({}, {app_id})",
        selected.binary_name()
    );
    if args.no_use {
        println!("activate it with `larkline profile use {name}`");
    } else {
        println!("active profile: {name}");
    }
    Ok(())
}

fn remove(ctx: &AppContext, name: &str, yes: bool, purge_secret: bool) -> anyhow::Result<()> {
    let profile = ctx
        .root
        .profile(name)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("unknown profile: {name}"))?;

    if !yes {
        print!("Delete profile {name}? type the name to confirm: ");
        std::io::stdout().flush()?;
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if input.trim() != name {
            bail!("aborted");
        }
    }

    with_config_lock(&ctx.config_file, |root| {
        delete_profile(root, name)?;
        Ok(())
    })?;

    if purge_secret && let Some(app) = profile.app() {
        let keystore = keystore_for(&ctx.root_dir, name)?;
        keystore.remove(&secret_key_for_app(&app.id))?;
    }

    println!("deleted profile {name}");
    Ok(())
}

fn show(ctx: &AppContext, name: Option<&str>) -> anyhow::Result<()> {
    let name = name.unwrap_or_else(|| ctx.profile_name());
    let profile = ctx
        .root
        .profile(name)
        .ok_or_else(|| anyhow::anyhow!("unknown profile: {name}"))?;
    println!("{}", serde_json::to_string_pretty(profile)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Commands;
    use clap::Parser;

    #[test]
    fn create_opencode_profile_sets_legacy_and_agents_fields() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_str().unwrap();
        let cli = Cli::try_parse_from([
            "larkline",
            "--home",
            home,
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
        .unwrap();
        let Commands::Profile(args) = &cli.command else {
            panic!("expected profile command");
        };
        execute(&cli, args).unwrap();

        let ctx = AppContext::load(&cli).unwrap();
        let profile = ctx.root.profile("demo").expect("profile saved");
        assert_eq!(
            profile.agent_kind,
            larkline_core::ProviderId::new("opencode")
        );
        assert_eq!(
            profile.enabled_agents(),
            larkline_core::provider_catalog::default_enabled_ids()
        );
        assert_eq!(
            profile.default_agent(),
            larkline_core::ProviderId::new("opencode")
        );
        assert_eq!(profile.default_agent().binary_name(), "opencode");

        let shown = serde_json::to_string_pretty(profile).unwrap();
        assert!(shown.contains("\"agentKind\": \"opencode\""), "{shown}");
        assert!(shown.contains("\"enabled\""), "{shown}");
        assert!(shown.contains("\"opencode\""), "{shown}");
    }

    #[test]
    fn create_omp_profile_enables_the_selected_opt_in_provider() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_str().unwrap();
        let cli = Cli::try_parse_from([
            "larkline",
            "--home",
            home,
            "profile",
            "create",
            "demo-omp",
            "--agent",
            "omp",
            "--app-id",
            "cli_omp_demo",
            "--app-secret",
            "secret",
        ])
        .unwrap();
        let Commands::Profile(args) = &cli.command else {
            panic!("expected profile command");
        };
        execute(&cli, args).unwrap();

        let ctx = AppContext::load(&cli).unwrap();
        let profile = ctx.root.profile("demo-omp").expect("profile saved");
        assert_eq!(profile.agent_kind, larkline_core::ProviderId::new("omp"));
        assert_eq!(
            profile.default_agent(),
            larkline_core::ProviderId::new("omp")
        );
        assert!(
            profile
                .enabled_agents()
                .contains(&larkline_core::ProviderId::new("omp"))
        );
        assert_eq!(
            larkline_core::ProviderId::new("claude").default_transport(),
            larkline_core::AgentTransport::NativeStdio
        );
        assert_eq!(
            larkline_core::ProviderId::new("codex").default_transport(),
            larkline_core::AgentTransport::NativeStdio
        );
        assert_eq!(
            larkline_core::ProviderId::new("pi").default_transport(),
            larkline_core::AgentTransport::NativeJsonRpc
        );
        assert_eq!(
            larkline_core::ProviderId::new("omp").default_transport(),
            larkline_core::AgentTransport::AcpStdio
        );
    }
}
