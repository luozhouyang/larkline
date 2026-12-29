use super::*;

#[tokio::test]
async fn help_command_sends_a_grouped_card_instead_of_a_text_wall() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let mentioned = with_mentions(group("@Larkline /help"), &[("ou_bot", "Larkline", true)]);
    bridge.core.handle_message(mentioned).await;

    let cards = bridge
        .platform
        .sent_cards
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert_eq!(cards.len(), 1, "expected one help card, got {cards:?}");
    let sent = bridge
        .platform
        .sent_text
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert!(
        sent.is_empty(),
        "/help should not send a text wall: {sent:?}"
    );

    let input =
        crate::application::commands::help::help_card_input(larkline_i18n::DisplayLocale::Zh);
    assert!(input.sections.len() >= 4);
    assert!(input.sections[0].expanded, "常用命令 should start open");
    assert!(
        input
            .sections
            .iter()
            .skip(1)
            .all(|section| !section.expanded),
        "secondary categories should start collapsed"
    );
    let commands: Vec<&str> = input
        .sections
        .iter()
        .flat_map(|section| section.entries.iter())
        .map(|entry| entry.command.as_str())
        .collect();
    for expected in [
        "/new", "/clear", "/session", "/resume", "/status", "/stop", "/agent", "/task", "/diff",
        "/project", "/test", "/build", "/lint", "/pr", "/ci", "/config", "/lang", "/doctor",
        "/help",
    ] {
        assert!(commands.contains(&expected), "help card missing {expected}");
    }
}

#[tokio::test]
async fn ordinary_command_replies_are_delivered_as_cards() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    bridge.core.handle_message(p2p("/pwd")).await;
    let cards = bridge
        .platform
        .sent_cards
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert_eq!(cards.len(), 1, "expected a result card for /pwd: {cards:?}");
    let sent = bridge
        .platform
        .sent_text
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert!(sent.is_empty(), "command reply should use a card: {sent:?}");
}

#[tokio::test]
async fn language_command_sets_scope_override_and_resets_to_profile_default() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let en = dispatch(&bridge, &p2p("/lang en"), "/lang en").await;
    assert!(en.reply.contains("English"), "{}", en.reply);
    assert!(
        matches!(
            en.effect,
            CommandEffect::LanguageChanged {
                ref scope,
                locale: larkline_i18n::DisplayLocale::En,
            } if scope == "oc_1"
        ),
        "{:?}",
        en.effect
    );
    assert_eq!(
        bridge.core.display_locale_for_scope("oc_1").await,
        larkline_i18n::DisplayLocale::En
    );
    assert_eq!(
        bridge
            .scope_settings_store()
            .lock()
            .await
            .get("oc_1")
            .and_then(|settings| settings.display_locale),
        Some(larkline_i18n::DisplayLocale::En)
    );

    let reset = dispatch(&bridge, &p2p("/lang reset"), "/lang reset").await;
    assert!(reset.reply.contains("中文"), "{}", reset.reply);
    assert_eq!(
        bridge.core.display_locale_for_scope("oc_1").await,
        larkline_i18n::DisplayLocale::Zh
    );
    assert_eq!(
        bridge
            .scope_settings_store()
            .lock()
            .await
            .get("oc_1")
            .and_then(|settings| settings.display_locale),
        None
    );
}

#[tokio::test]
async fn language_command_card_buttons_switch_language() {
    use larkline_contract::model::action::{
        CardActionEvent, CardActionOperator, CardActionPayload,
    };
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    let shown = dispatch(&bridge, &p2p("/lang"), "/lang").await;
    assert!(shown.card.is_some());
    let action_name = "lang:en";
    let token = bridge.callback_token_for("oc_1", action_name);
    let action = CardActionEvent {
        operator: CardActionOperator {
            open_id: Some("ou_admin".into()),
            ..CardActionOperator::default()
        },
        action: CardActionPayload {
            value: json!({
                "__bridge_cb": true,
                "action": action_name,
                "scope": "oc_1",
                "token": token,
            }),
            form_value: None,
            raw: json!({}),
        },
        card_context: None,
        raw: json!({}),
    };
    let status = bridge.core.handle_card_action(&action).await;
    assert_eq!(status.as_deref(), Some("Display language set to English."));
    assert_eq!(
        bridge.core.display_locale_for_scope("oc_1").await,
        larkline_i18n::DisplayLocale::En
    );
}

#[tokio::test]
async fn language_defaults_to_profile_setting_and_reports_source() {
    let root = tempfile::tempdir().unwrap();
    let mut profile = plain_profile();
    profile.preferences = Some(Preferences {
        display_locale: Some(larkline_i18n::DisplayLocale::En),
        ..Default::default()
    });
    let bridge = test_bridge(root.path(), profile);
    assert_eq!(
        bridge.core.display_locale_for_scope("oc_1").await,
        larkline_i18n::DisplayLocale::En
    );
    let shown = dispatch(&bridge, &p2p("/lang"), "/lang").await;
    assert!(
        shown.reply.contains("Current language: English"),
        "{}",
        shown.reply
    );
    assert!(
        shown.reply.contains("Profile default: English"),
        "{}",
        shown.reply
    );
}

#[tokio::test]
async fn english_command_replies_and_help_use_english_labels() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), plain_profile());
    dispatch(&bridge, &p2p("/lang en"), "/lang en").await;

    let session = dispatch(&bridge, &p2p("/session show"), "/session show").await;
    let localized = larkline_i18n::localize_text(larkline_i18n::DisplayLocale::En, &session.reply);
    assert!(localized.contains("Current session"), "{localized}");

    let help =
        crate::application::commands::help::help_card_input(larkline_i18n::DisplayLocale::En);
    assert_eq!(help.title, "Larkline command help");
    assert!(
        help.sections
            .iter()
            .any(|section| section.title == "Common")
    );
    assert!(
        help.sections
            .iter()
            .flat_map(|section| section.entries.iter())
            .any(|entry| entry.command == "/lang"
                && entry.description.contains("display language"))
    );
}

#[tokio::test]
async fn english_help_contains_no_legacy_chinese_in_static_labels() {
    let help =
        crate::application::commands::help::help_card_input(larkline_i18n::DisplayLocale::En);
    assert!(!help.title.chars().any(is_han), "{}", help.title);
    assert!(!help.subtitle.chars().any(is_han), "{}", help.subtitle);
    for section in &help.sections {
        assert!(
            !section.title.chars().any(is_han),
            "section title still Chinese: {}",
            section.title
        );
        for entry in &section.entries {
            assert!(
                !entry.description.chars().any(is_han),
                "description for {} still Chinese: {}",
                entry.command,
                entry.description
            );
            assert!(
                !entry.usage.chars().any(is_han),
                "usage for {} still Chinese: {}",
                entry.command,
                entry.usage
            );
        }
    }
}

fn is_han(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c)
}

#[tokio::test]
async fn english_localizes_representative_command_replies() {
    let root = tempfile::tempdir().unwrap();
    let bridge = test_bridge(root.path(), admin_profile());
    for command in [
        "/session show",
        "/agent list",
        "/agent capabilities",
        "/ps",
        "/task",
        "/task list",
        "/resume",
        "/resume page 2",
        "/diff",
        "/project",
        "/account",
        "/timeout",
        "/ws list",
    ] {
        let outcome = dispatch(&bridge, &p2p(command), command).await;
        let localized =
            larkline_i18n::localize_text(larkline_i18n::DisplayLocale::En, &outcome.reply);
        assert!(
            !localized.chars().any(is_han),
            "{command} still contains Chinese: {localized}"
        );
    }
}
