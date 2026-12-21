//! `larkline run` — foreground bridge.
//!
//! Milestone 1 wires the real WebSocket event stream end to end and prints
//! inbound events. The run flow (policy -> card -> agent -> session) lands on
//! top of this in the next milestone; `--dry-run` validates everything the
//! loop needs without connecting.

use std::sync::Arc;

use anyhow::{Context as _, bail};
use lark_channel::event::{
    ChannelEvent, EventLoop, EventLoopOptions, OpenApiWebSocketEventConnector,
};
use lark_channel::lark_openapi::{TokioTungsteniteWebSocketTransport, WebSocketEventAck};
use larkline_bridge::Bridge;
use larkline_core::{AgentKind, ProfileConfig};
use larkline_lark::Channel;

use crate::cli::{AgentArg, Cli, RunArgs};
use crate::context::AppContext;
use crate::registry::{RegisterOptions, Registration};

pub async fn execute(cli: &Cli, args: &RunArgs) -> anyhow::Result<()> {
    let ctx = AppContext::load(cli)?;
    let mut profile = ctx.require_profile()?.clone();
    // Capture the persisted default agent before the transient `--agent`
    // override is applied to the in-memory profile. Legacy session migration
    // must bind old sessions to the profile's own default, not this process's
    // one-shot override.
    let persisted_default_agent = profile.default_agent();
    let default_agent = apply_run_agent_override(&mut profile, args.agent);
    let app = profile
        .app()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("profile {} has no app credentials", ctx.profile_name()))?;
    if app.id.is_empty() {
        bail!("profile {} has an empty app id", ctx.profile_name());
    }

    let secret = ctx.app_secret()?;
    let agent_binary = larkline_agent::ResolvedBinary {
        path: crate::context::resolve_agent_binary_for_profile(Some(&profile), default_agent)
            .with_context(|| {
                format!(
                    "{} is not installed; install it, set {}_BIN, or configure agents.binaries.{}",
                    default_agent.display_name(),
                    default_agent.binary_name().to_ascii_uppercase(),
                    default_agent.binary_name()
                )
            })?,
    };

    let cwd = args
        .cwd
        .clone()
        .unwrap_or_else(|| ctx.paths.default_workspace_dir.clone());
    std::fs::create_dir_all(&cwd).ok();

    println!(
        "larkline {} — profile={} app={} tenant={:?} agent={} ({}) ({})",
        larkline_core::VERSION,
        ctx.profile_name(),
        app.id,
        app.tenant,
        default_agent.display_name(),
        default_agent.binary_name(),
        agent_binary.path.display()
    );
    println!("workspace: {}", cwd.display());
    println!(
        "reply mode: {:?}  max runs: {}",
        profile.message_reply(),
        profile.max_concurrent_runs()
    );
    let meeting_config = larkline_bridge::meeting::config_from_profile(&profile);
    println!(
        "meeting: {} (trigger {:?}, poll {}ms, respondIn {:?})",
        if meeting_config.enabled {
            "enabled"
        } else {
            "disabled"
        },
        meeting_config.trigger,
        meeting_config.poll_interval_ms,
        meeting_config.respond_in
    );

    if args.dry_run {
        println!("\ndry run ok; no connection made");
        return Ok(());
    }

    let channel = Channel::new(app.id.clone(), secret.clone(), app.tenant);
    let bridge = Arc::new(Bridge::new_with_migration_default_agent(
        channel.clone(),
        profile.clone(),
        agent_binary.path.clone(),
        cwd.clone(),
        None,
        None,
        ctx.paths.clone(),
        Some(secret.as_str()),
        persisted_default_agent,
    )?);
    println!("sessions: {}", bridge.sessions_path().display());
    let restored = bridge.restored_pending_count();
    if restored > 0 {
        println!("pending: {restored} restored message(s)");
    }
    // `Bridge::new` restored the persisted queue but does not spawn tasks in a
    // constructor; the runtime is live here, so start the driver now.
    bridge.resume_pending();

    // Register this process before connecting so `larkline ps` / `kill` can see
    // it from the moment it starts talking to Feishu. Registration prunes dead
    // entries and writes atomically under the registry lock.
    //
    // `botName` is intentionally absent: `lark-channel` 0.6 has no bot-identity
    // accessor, so the display name is not known after the WebSocket
    // handshake. `Registration::update_bot_name` is the hook for when the SDK
    // exposes one.
    let registration = Registration::register(
        &ctx.root_dir,
        RegisterOptions {
            app_id: app.id.clone(),
            tenant: app.tenant,
            profile_name: ctx.profile_name().to_string(),
            agent_kind: default_agent,
            config_path: ctx.config_file.clone(),
            version: larkline_core::VERSION.to_string(),
        },
    )?;
    println!(
        "process: {} (pid {})",
        registration.id(),
        std::process::id()
    );

    // The in-meeting agent polls `bots/events` on its own Tokio task. Starting
    // it here (rather than inside `Bridge::new`) keeps construction synchronous
    // and makes the runtime dependency explicit.
    if meeting_config.enabled {
        if bridge.start_meeting() {
            println!("meeting poller: started");
        } else {
            println!("meeting poller: could not start (no tokio runtime?)");
        }
    }

    let connector = OpenApiWebSocketEventConnector::new(
        channel.openapi().clone(),
        TokioTungsteniteWebSocketTransport::new(),
    );
    let mut event_loop = EventLoop::with_options(
        connector,
        EventLoopOptions::default().with_unlimited_reconnects(),
    );

    println!("\nconnecting to the Feishu long connection… (ctrl-c to stop)");
    let outcome: anyhow::Result<()> = tokio::select! {
        result = event_loop.run({
            let bridge = Arc::clone(&bridge);
            move |event| {
                let bridge = Arc::clone(&bridge);
                async move {
                    match event.event.clone() {
                        ChannelEvent::Message(message) => {
                            tracing::info!(
                                chat = %message.chat_id,
                                sender = %message.sender_id,
                                "inbound message"
                            );
                            bridge.handle_message(*message).await;
                        }
                        ChannelEvent::CardAction(action) => {
                            if let Some(status) = bridge.handle_card_action(&action).await {
                                tracing::info!(%status, "card action handled");
                            }
                        }
                        ChannelEvent::Unknown { raw, .. } => {
                            // The SDK types only messages and card actions.
                            if larkline_bridge::comments::is_file_comment_event(&raw) {
                                // Cloud-doc comment @-mentions
                                // (`drive.notice.comment_add_v1`) arrive here
                                // with the whole platform payload; hand them to
                                // the comment flow, which parses it itself.
                                tracing::info!("inbound file-comment event");
                                // Detached on purpose: a comment run can take
                                // minutes, and the event loop must keep
                                // acknowledging frames and heartbeats.
                                let bridge = Arc::clone(&bridge);
                                tokio::spawn(async move {
                                    bridge.handle_comment_event(&raw).await;
                                });
                            } else if bridge.handle_meeting_event(&raw) {
                                // `vc.bot.meeting_*` frames feed the meeting
                                // manager; the poller is the gap-fill lane.
                                tracing::debug!("routed meeting event");
                            } else {
                                tracing::debug!("ignoring unhandled event type");
                            }
                        }
                    }
                    Ok(WebSocketEventAck::ok())
                }
            }
        }) => match result {
            Ok(_) => Ok(()),
            Err(err) => Err(anyhow::Error::from(err)),
        },
        _ = wait_for_shutdown() => {
            println!("\nstopping");
            Ok(())
        }
    };

    // Unregister first: leaving meetings can take up to five seconds, while
    // `larkline kill` only waits two before escalating to SIGKILL. Removing the
    // entry up front means a forced stop does not leave a stale entry behind.
    if let Err(err) = registration.unregister() {
        // Shutdown must not fail because the state directory became read-only;
        // the next writer prunes the pid anyway.
        tracing::warn!(error = %err, "failed to remove the process registry entry");
    }

    // Leave the meetings we joined before dropping the bridge, so the bot does
    // not linger as a participant after the process exits.
    bridge.stop_meeting().await;
    // Release every instantiated agent adapter (including any long-lived ACP
    // child processes) before returning.
    bridge.shutdown_agents().await;
    outcome
}

/// Pick the effective run agent: an explicit `--agent` overrides the profile
/// default for this process only (not persisted), otherwise use the profile's
/// `default_agent()`.
pub(crate) fn apply_run_agent_override(
    profile: &mut ProfileConfig,
    agent: Option<AgentArg>,
) -> AgentKind {
    match agent {
        Some(arg) => {
            let kind = AgentKind::from(arg);
            profile.agent_kind = kind;
            profile.defaults.get_or_insert_with(Default::default).agent = Some(kind);
            if let Some(agents) = profile.agents.as_mut()
                && let Some(enabled) = agents.enabled.as_mut()
                && !enabled.contains(&kind)
            {
                enabled.push(kind);
            }
            kind
        }
        None => profile.default_agent(),
    }
}

/// Resolve on ctrl-c, or on SIGTERM where the platform has it.
///
/// SIGTERM matters for the OS service managers (`larkline start` installs a
/// launchd/systemd unit) which stop the bridge with that signal instead of a
/// terminal interrupt.
async fn wait_for_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "cannot listen for SIGTERM; only ctrl-c will stop the bridge"
                );
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use larkline_core::AgentsConfig;

    #[test]
    fn run_without_override_uses_profile_default_agent() {
        let mut profile = ProfileConfig {
            agent_kind: AgentKind::Opencode,
            ..ProfileConfig::default()
        };
        assert_eq!(
            apply_run_agent_override(&mut profile, None),
            AgentKind::Opencode
        );
    }

    #[test]
    fn run_agent_override_wins_even_if_not_enabled() {
        let mut profile = ProfileConfig {
            agent_kind: AgentKind::Claude,
            agents: Some(AgentsConfig {
                enabled: Some(vec![AgentKind::Claude]),
                binaries: None,
            }),
            ..ProfileConfig::default()
        };
        let chosen = apply_run_agent_override(&mut profile, Some(AgentArg::Opencode));
        assert_eq!(chosen, AgentKind::Opencode);
        assert_eq!(profile.default_agent(), AgentKind::Opencode);
        assert!(profile.enabled_agents().contains(&AgentKind::Opencode));
        assert_eq!(
            profile.defaults.as_ref().and_then(|d| d.agent),
            Some(AgentKind::Opencode)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dry_run_opencode_fake_binary_does_not_connect_or_invoke_agent() {
        let _guard = crate::context::TEST_ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&home).unwrap();
        let marker = dir.path().join("agent-invoked");
        let script = crate::context::write_executable_script(
            dir.path(),
            "opencode",
            &format!("touch '{}'\nexit 0", marker.display()),
        );

        let create_cli = Cli::try_parse_from([
            "larkline",
            "--home",
            home.to_str().unwrap(),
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
        let crate::cli::Commands::Profile(profile_args) = &create_cli.command else {
            panic!("expected profile command");
        };
        crate::commands::profile::execute(&create_cli, profile_args).unwrap();

        let previous = std::env::var_os("OPENCODE_BIN");
        unsafe {
            std::env::set_var("OPENCODE_BIN", &script);
        }
        let run_cli = Cli::try_parse_from([
            "larkline",
            "--home",
            home.to_str().unwrap(),
            "run",
            "--dry-run",
            "--cwd",
            work.to_str().unwrap(),
        ])
        .unwrap();
        let crate::cli::Commands::Run(run_args) = &run_cli.command else {
            panic!("expected run command");
        };
        let result = execute(&run_cli, run_args).await;
        unsafe {
            match previous {
                Some(value) => std::env::set_var("OPENCODE_BIN", value),
                None => std::env::remove_var("OPENCODE_BIN"),
            }
        }
        result.unwrap();
        assert!(
            !marker.exists(),
            "dry-run must not launch agent probes or ACP services"
        );
        let ctx = crate::context::AppContext::load(&run_cli).unwrap();
        assert!(
            !ctx.paths.user_registry_file.exists(),
            "dry-run must not register or connect"
        );
    }
}
