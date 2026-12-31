//! `larkline run` — foreground bridge.
//!
//! Milestone 1 wires the real WebSocket event stream end to end and prints
//! inbound events. The run flow (policy -> card -> agent -> session) lands on
//! top of this in the next milestone; `--dry-run` validates everything the
//! loop needs without connecting.

use std::sync::Arc;
use std::time::Duration;

use crate::runtime::keepalive::start_keepalive;
use anyhow::{Context as _, bail};
use lark_channel::event::{
    CardActionResponse, CardActionToast, CardActionToastType, ChannelEvent, EventLoop,
    EventLoopOptions, OpenApiWebSocketEventConnector,
};
use lark_channel::lark_openapi::{TokioTungsteniteWebSocketTransport, WebSocketEventAck};
use larkline_core::{ProfileConfig, ProviderId};

use crate::cli::{Cli, RunArgs};
use crate::context::AppContext;
use crate::registry::{RegisterOptions, Registration};
use crate::runtime::build_runtime;
use crate::runtime::connection::{
    ConnectionTracker, RunKeepaliveHost, TrackedConnector, run_supervised,
};

pub async fn execute(cli: &Cli, args: &RunArgs) -> anyhow::Result<()> {
    let ctx = AppContext::load(cli)?;
    let locale = ctx.display_locale(cli)?;
    let mut profile = ctx.require_profile()?.clone();
    profile
        .preferences
        .get_or_insert_with(Default::default)
        .display_locale = Some(locale);
    // Capture the persisted default agent before the transient `--agent`
    // override is applied to the in-memory profile. Legacy session migration
    // must bind old sessions to the profile's own default, not this process's
    // one-shot override.
    let persisted_default_agent = profile.default_agent();
    let default_agent = apply_run_agent_override(&mut profile, args.agent.as_deref())?;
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
                    "{} is not installed; install it, set {}, or configure agents.binaries.{}",
                    default_agent.display_name(),
                    default_agent.env_bin_var(),
                    default_agent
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
    let meeting_config = larkline_meeting::domain::config_from_profile(&profile);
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

    let tracker = Arc::new(ConnectionTracker::new());
    let runtime = Arc::new(build_runtime(
        &ctx,
        profile.clone(),
        agent_binary.path.clone(),
        cwd.clone(),
        &secret,
        Some(persisted_default_agent),
    )?);
    let startup_bot_name = match tokio::time::timeout(
        Duration::from_secs(3),
        runtime.channel.rest().fetch_bot_info(),
    )
    .await
    {
        Ok(Ok((open_id, app_name))) => {
            runtime
                .core
                .set_bot_identity(open_id.clone(), app_name.clone());
            tracing::info!(
                bot_open_id = ?open_id,
                bot_name = ?app_name,
                "fetched bot identity"
            );
            app_name
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "failed to fetch bot identity at startup");
            None
        }
        Err(_) => {
            tracing::warn!("timed out fetching bot identity at startup");
            None
        }
    };
    println!(
        "sessions: {}",
        runtime
            .core
            .sessions_path()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "(memory)".to_string())
    );
    if let Some(report) = runtime.recover_durable().await
        && (report.recovered_turns > 0 || report.closed_interactions > 0)
    {
        println!(
            "durable recovery: {} turn(s) ({} interrupted, {} unknown, {} terminal-event, {} reconstructed), {} interaction(s) closed, {} outbox due",
            report.recovered_turns,
            report.interrupted_turns,
            report.unknown_turns,
            report.terminal_event_turns,
            report.reconstructed_turns,
            report.closed_interactions,
            report.due_outbox
        );
    }
    let (event_result, cleanup_result) = runtime.core.run_startup_maintenance_once().await;
    match event_result {
        Ok(report) if report.pruned_events > 0 => println!(
            "retention: pruned {} event(s) older than {} day(s)",
            report.pruned_events, report.retention_days
        ),
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "startup event retention failed"),
    }
    match cleanup_result {
        Ok(Some(report))
            if report.sessions
                + report.top_level_sessions
                + report.turns
                + report.events
                + report.outbox
                + report.outbox_operations
                + report.interaction_operations
                + report.inbound_messages
                + report.messages
                + report.interactions
                + report.orphan_rows_removed
                > 0 =>
        {
            println!(
                "cleanup: sessions={} top_sessions={} turns={} events={} messages={} interactions={} inbound={} outbox={} outbox_ops={} interaction_ops={} skipped_sessions={} orphans_removed={}",
                report.sessions,
                report.top_level_sessions,
                report.turns,
                report.events,
                report.messages,
                report.interactions,
                report.inbound_messages,
                report.outbox,
                report.outbox_operations,
                report.interaction_operations,
                report.skipped_sessions,
                report.orphan_rows_removed
            );
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "startup durable cleanup failed"),
    }
    runtime.start_maintenance();
    runtime.start_outbox_dispatcher();
    let restored = runtime.core.restored_pending_count();
    if restored > 0 {
        println!("pending: {restored} restored message(s)");
    }
    // The constructor restored the persisted queue but does not spawn tasks;
    // the runtime is live here, so start the driver now.
    runtime.core.resume_pending();
    let connection_control: Arc<dyn larkline_contract::ports::connection::ConnectionControl> =
        tracker.clone();
    runtime.core.set_connection_control(connection_control);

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
    if let Some(bot_name) = startup_bot_name.as_deref()
        && let Err(err) = registration.update_bot_name(bot_name)
    {
        tracing::warn!(error = %err, "failed to update bot name in process registry");
    }
    println!(
        "process: {} (pid {})",
        registration.id(),
        std::process::id()
    );

    // The in-meeting agent polls `bots/events` on its own Tokio task. Starting
    // it here (rather than inside `build_runtime`) keeps construction
    // synchronous and makes the runtime dependency explicit.
    if meeting_config.enabled {
        if runtime.start_meeting() {
            println!("meeting poller: started");
        } else {
            println!("meeting poller: could not start (no tokio runtime?)");
        }
    }

    let connector = TrackedConnector::new(
        OpenApiWebSocketEventConnector::new(
            runtime.channel.openapi().clone(),
            TokioTungsteniteWebSocketTransport::new(),
        ),
        Arc::clone(&tracker),
    );
    let mut event_loop = EventLoop::with_options(
        connector,
        EventLoopOptions::default()
            .with_unlimited_reconnects()
            .with_server_reconnect_config(true)
            .with_heartbeat_timeout(Some(Duration::from_secs(90))),
    );
    let keepalive = start_keepalive(Arc::new(RunKeepaliveHost::new(
        Arc::clone(&tracker),
        runtime.channel.rest().base_url().to_string(),
    )));

    let connecting = larkline_i18n::Localizer::new(locale).t("cli.connecting", &[]);
    println!("\n{connecting}");
    let handler = {
        let runtime = Arc::clone(&runtime);
        move |event: lark_channel::event::ReceivedEvent| {
            let runtime = Arc::clone(&runtime);
            async move { Ok(dispatch_channel_event(&runtime, event.event).await) }
        }
    };
    let outcome: anyhow::Result<()> = run_supervised(&mut event_loop, &tracker, handler, async {
        wait_for_shutdown().await;
        println!("\nstopping");
    })
    .await
    .map_err(anyhow::Error::from);
    keepalive.stop();

    // Unregister first: leaving meetings can take up to five seconds, while
    // `larkline kill` only waits two before escalating to SIGKILL. Removing the
    // entry up front means a forced stop does not leave a stale entry behind.
    if let Err(err) = registration.unregister() {
        // Shutdown must not fail because the state directory became read-only;
        // the next writer prunes the pid anyway.
        tracing::warn!(error = %err, "failed to remove the process registry entry");
    }

    // Leave the meetings we joined and release every agent adapter before exiting.
    runtime.shutdown().await;
    outcome
}

async fn dispatch_channel_event(
    runtime: &Arc<crate::runtime::Runtime>,
    event: ChannelEvent,
) -> WebSocketEventAck {
    match event {
        ChannelEvent::Message(message) => {
            tracing::info!(
                chat = %message.chat_id,
                sender = %message.sender_id,
                "inbound message"
            );
            let message = crate::runtime::channel::inbound_message(*message);
            // Offload message processing to a per-scope FIFO worker so slow
            // commands or HTTP calls never block WebSocket ACKs/heartbeats.
            runtime.dispatch_inbound_message(message);
            WebSocketEventAck::ok()
        }
        ChannelEvent::CardAction(action) => {
            let action = crate::runtime::channel::card_action(*action);
            let status = runtime.handle_card_action_event(&action).await;
            if let Some(status) = status.as_deref() {
                tracing::info!(%status, "card action handled");
            }
            let followup = match runtime
                .core
                .followup_card_for_wizard_callback(&action)
                .await
            {
                Some(card) => Some(card),
                None => {
                    runtime
                        .core
                        .followup_card_for_resume_callback(&action)
                        .await
                }
            };
            card_action_response(status, followup)
                .to_websocket_ack()
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "cannot encode card action ack response");
                    WebSocketEventAck::ok()
                })
        }
        ChannelEvent::Unknown { raw, .. } => {
            runtime.handle_unknown_raw(&raw).await;
            WebSocketEventAck::ok()
        }
    }
}

fn card_action_response(
    status: Option<String>,
    followup: Option<larkline_kernel::domain::RenderedCard>,
) -> CardActionResponse {
    let mut response = CardActionResponse::new();
    if let Some(status) = status {
        response = response.with_toast(CardActionToast::new(CardActionToastType::Info, status));
    }
    if let Some(card) = followup {
        match lark_channel::Card::from_value(card.as_value().clone()) {
            Ok(card) => response = response.with_card(card),
            Err(error) => tracing::warn!(%error, "cannot encode callback followup card"),
        }
    }
    response
}

/// Pick the effective run agent: an explicit `--agent` overrides the profile
/// default for this process only (not persisted), otherwise use the profile's
/// `default_agent()`.
pub(crate) fn apply_run_agent_override(
    profile: &mut ProfileConfig,
    agent: Option<&str>,
) -> anyhow::Result<ProviderId> {
    match agent {
        Some(raw) => {
            let provider = crate::context::resolve_profile_provider(profile, raw)?;
            profile.agent_kind = provider;
            profile.defaults.get_or_insert_with(Default::default).agent = Some(provider);
            let agents = profile.agents.get_or_insert_with(Default::default);
            if let Some(enabled) = agents.enabled.as_mut()
                && !enabled.contains(&provider)
            {
                enabled.push(provider);
            }
            agents
                .providers
                .get_or_insert_with(Default::default)
                .entry(provider)
                .or_default()
                .enabled = Some(true);
            Ok(provider)
        }
        None => Ok(profile.default_agent()),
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
    fn card_action_ack_carries_status_and_wizard_followup_card() {
        let card = larkline_kernel::domain::RenderedCard::from_value(serde_json::json!({
            "schema": "2.0",
            "config": { "update_multi": true },
            "body": { "elements": [{ "tag": "markdown", "content": "Codex" }] },
        }))
        .expect("valid card");
        let response = card_action_response(Some("已选择 Codex。".to_string()), Some(card));
        let value = serde_json::to_value(&response).expect("serialize response");
        assert_eq!(value["toast"]["content"], "已选择 Codex。");
        assert_eq!(value["card"]["type"], "raw");
        assert_eq!(
            value["card"]["data"]["body"]["elements"][0]["content"],
            "Codex"
        );
    }

    #[test]
    fn run_without_override_uses_profile_default_agent() {
        let mut profile = ProfileConfig {
            agent_kind: ProviderId::new("opencode"),
            ..ProfileConfig::default()
        };
        assert_eq!(
            apply_run_agent_override(&mut profile, None).unwrap(),
            ProviderId::new("opencode")
        );
    }

    #[test]
    fn run_agent_override_wins_even_if_not_enabled() {
        let mut profile = ProfileConfig {
            agent_kind: ProviderId::new("claude"),
            agents: Some(AgentsConfig {
                enabled: Some(vec![ProviderId::new("claude")]),
                binaries: None,
                ..Default::default()
            }),
            ..ProfileConfig::default()
        };
        let chosen = apply_run_agent_override(&mut profile, Some("opencode")).unwrap();
        assert_eq!(chosen, ProviderId::new("opencode"));
        assert_eq!(profile.default_agent(), ProviderId::new("opencode"));
        assert!(
            profile
                .enabled_agents()
                .contains(&ProviderId::new("opencode"))
        );
        assert_eq!(
            profile.defaults.as_ref().and_then(|d| d.agent),
            Some(ProviderId::new("opencode"))
        );
    }

    #[test]
    fn run_agent_override_selects_default_preset() {
        let mut profile = ProfileConfig {
            agent_kind: ProviderId::new("claude"),
            ..ProfileConfig::default()
        };
        let chosen = apply_run_agent_override(&mut profile, Some("qwen-code")).unwrap();
        assert_eq!(chosen, ProviderId::new("qwen"));
        assert!(profile.enabled_agents().contains(&ProviderId::new("qwen")));
        assert_eq!(profile.default_agent(), ProviderId::new("qwen"));
        assert_eq!(
            profile
                .agents
                .as_ref()
                .and_then(|agents| agents.providers.as_ref())
                .and_then(|providers| providers.get(&ProviderId::new("qwen")))
                .and_then(|provider| provider.enabled),
            Some(true)
        );
    }

    #[test]
    fn run_agent_override_reenables_explicitly_disabled_provider() {
        let mut profile = ProfileConfig {
            agent_kind: ProviderId::new("claude"),
            agents: Some(AgentsConfig {
                enabled: Some(vec![ProviderId::new("claude")]),
                providers: Some(std::collections::BTreeMap::from([(
                    ProviderId::new("qwen"),
                    larkline_core::ProviderConfig {
                        enabled: Some(false),
                        ..Default::default()
                    },
                )])),
                ..Default::default()
            }),
            ..ProfileConfig::default()
        };
        let chosen = apply_run_agent_override(&mut profile, Some("qwen")).unwrap();
        assert_eq!(chosen, ProviderId::new("qwen"));
        assert!(profile.enabled_agents().contains(&ProviderId::new("qwen")));
        assert_eq!(profile.default_agent(), ProviderId::new("qwen"));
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
