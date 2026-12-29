use crate::commands::*;
use crate::config::{AgentsConfig, ProfileConfig, ProviderConfig};
use larkline_kernel::domain::AgentTransport;
#[test]
fn parses_agent_subcommands_and_rejects_bad_shapes() {
    assert_eq!(parse_agent(""), AgentCommand::List);
    assert_eq!(parse_agent("list"), AgentCommand::List);
    assert_eq!(parse_agent("LIST"), AgentCommand::List);
    assert_eq!(parse_agent("show"), AgentCommand::Show);
    assert_eq!(
        parse_agent("use codex"),
        AgentCommand::Use("codex".to_string())
    );
    assert_eq!(parse_agent("USE pi"), AgentCommand::Use("pi".to_string()));
    assert_eq!(parse_agent("capabilities"), AgentCommand::Capabilities);
    assert_eq!(parse_agent("caps"), AgentCommand::Capabilities);
    assert_eq!(parse_agent("use"), AgentCommand::Usage);
    assert_eq!(parse_agent("list extra"), AgentCommand::Usage);
    assert_eq!(parse_agent("show codex"), AgentCommand::Usage);
    assert_eq!(parse_agent("capabilities extra"), AgentCommand::Usage);
    assert_eq!(parse_agent("nope"), AgentCommand::Usage);
}

#[test]
fn provider_ids_cover_every_stable_provider() {
    for (raw, expected) in [
        ("claude", AgentKind::Claude),
        ("claude-code", AgentKind::Claude),
        ("claude code", AgentKind::Claude),
        ("codex", AgentKind::Codex),
        ("CODEX", AgentKind::Codex),
        ("opencode", AgentKind::Opencode),
        ("open-code", AgentKind::Opencode),
        ("pi", AgentKind::Pi),
        ("pi-coding-agent", AgentKind::Pi),
        ("omp", AgentKind::Omp),
        ("oh-my-pi", AgentKind::Omp),
    ] {
        assert_eq!(parse_provider_id(raw), Some(expected), "raw={raw}");
        assert_eq!(parse_session_agent(raw), Some(expected), "raw={raw}");
    }
    assert_eq!(parse_provider_id("bogus"), None);
    assert_eq!(parse_provider_id(""), None);
}

#[test]
fn agent_transport_defaults_and_profile_overrides() {
    let profile = ProfileConfig::default();
    assert_eq!(
        agent_transport(&profile, AgentKind::Claude),
        AgentTransport::NativeStdio
    );
    assert_eq!(
        agent_transport(&profile, AgentKind::Codex),
        AgentTransport::NativeStdio
    );
    assert_eq!(
        agent_transport(&profile, AgentKind::Opencode),
        AgentTransport::AcpStdio
    );
    assert_eq!(
        agent_transport(&profile, AgentKind::Pi),
        AgentTransport::NativeJsonRpc
    );
    assert_eq!(
        agent_transport(&profile, AgentKind::Omp),
        AgentTransport::AcpStdio
    );
    assert!(!agent_transport_is_configured(&profile, AgentKind::Claude));

    let configured = ProfileConfig {
        agents: Some(AgentsConfig {
            providers: Some(std::collections::BTreeMap::from([
                (
                    AgentKind::Claude,
                    ProviderConfig {
                        transport: Some("acp".to_string()),
                        ..ProviderConfig::default()
                    },
                ),
                (
                    AgentKind::Pi,
                    ProviderConfig {
                        transport: Some("native".to_string()),
                        mode: Some("rpc".to_string()),
                        args: Some(vec!["--serve".to_string()]),
                        ..ProviderConfig::default()
                    },
                ),
            ])),
            ..AgentsConfig::default()
        }),
        ..ProfileConfig::default()
    };
    assert_eq!(
        agent_transport(&configured, AgentKind::Claude),
        AgentTransport::AcpStdio
    );
    assert_eq!(
        agent_transport(&configured, AgentKind::Pi),
        AgentTransport::NativeStdio
    );
    assert!(agent_transport_is_configured(
        &configured,
        AgentKind::Claude
    ));
    // Invalid explicit values fall back to the provider default.
    let invalid = ProfileConfig {
        agents: Some(AgentsConfig {
            providers: Some(std::collections::BTreeMap::from([(
                AgentKind::Pi,
                ProviderConfig {
                    transport: Some("bogus".to_string()),
                    ..ProviderConfig::default()
                },
            )])),
            ..AgentsConfig::default()
        }),
        ..ProfileConfig::default()
    };
    assert_eq!(
        agent_transport(&invalid, AgentKind::Pi),
        AgentTransport::NativeJsonRpc
    );
    assert!(!agent_transport_is_configured(&invalid, AgentKind::Pi));
}

#[test]
fn agent_preserves_pending_only_for_read_only_subcommands() {
    assert!(preserves_pending("/agent", ""));
    assert!(preserves_pending("/agent", "list"));
    assert!(preserves_pending("/agent", "show"));
    assert!(preserves_pending("/agent", "capabilities"));
    assert!(!preserves_pending("/agent", "use codex"));
    assert!(preserves_pending("/agent", "bogus"));
    assert!(is_owned_command("/agent"));
    assert!(!is_admin_command("/agent"));
}

#[test]
fn display_locale_is_a_valid_config_preference() {
    assert_eq!(
        parse_config_set("displayLocale", "en", larkline_i18n::Localizer::zh()).unwrap(),
        PreferenceEdit::DisplayLocale(larkline_i18n::DisplayLocale::En)
    );
    assert_eq!(
        parse_config_set("displayLocale", "中文", larkline_i18n::Localizer::zh()).unwrap(),
        PreferenceEdit::DisplayLocale(larkline_i18n::DisplayLocale::Zh)
    );
    assert!(parse_config_set("displayLocale", "fr", larkline_i18n::Localizer::zh()).is_err());
    assert!(
        larkline_i18n::Localizer::zh()
            .t(crate::commands::CONFIG_USAGE_KEY, &[])
            .contains("displayLocale <zh|en>")
    );
}
