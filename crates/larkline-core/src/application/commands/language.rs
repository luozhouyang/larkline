//! `/lang`: inspect or change the display language for the current scope.

use std::sync::Arc;

use larkline_i18n::{DisplayLocale, t};
use serde_json::json;

use crate::application::commands::{CommandEffect, CommandOutcome};
use crate::application::run::{CoreRuntime, scope_key};
use larkline_contract::model::action::CardActionContext;
use larkline_contract::presentation::cards::{PanelCardButton, PanelCardInput};
use larkline_kernel::domain::message::InboundMessage;

async fn language_body(bridge: &Arc<CoreRuntime>, scope: &str) -> (DisplayLocale, String) {
    let (effective, profile_default, source) = bridge.display_locale_source(scope).await;
    let source_label = match source {
        "scope" => t(effective, "language.source_scope", &[]),
        "profile" => t(effective, "language.source_profile", &[]),
        _ => t(effective, "language.source_default", &[]),
    };
    let body = format!(
        "{}\n{}\n{}\n{}\n{}",
        t(
            effective,
            "language.current",
            &[("locale", effective.native_name())]
        ),
        t(
            effective,
            "language.profile_default",
            &[("locale", profile_default.native_name())]
        ),
        t(effective, "language.source", &[("source", &source_label)]),
        t(effective, "language.hint", &[]),
        t(effective, "language.usage", &[]),
    );
    (effective, body)
}

async fn language_card(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
) -> larkline_kernel::domain::card::RenderedCard {
    let (effective, body) = language_body(bridge, scope).await;
    let title = t(effective, "language.title", &[]);
    let buttons = ["zh", "en", "reset"]
        .into_iter()
        .map(|code| {
            let action = format!("lang:{code}");
            let label = match code {
                "zh" => t(effective, "language.button_zh", &[]),
                "en" => t(effective, "language.button_en", &[]),
                _ => t(effective, "language.button_reset", &[]),
            };
            let token = bridge.callback_token_for(scope, &action);
            let value = json!({
                "__bridge_cb": true,
                "action": action,
                "scope": scope,
                "token": token,
            });
            let kind = match code {
                "zh" if effective == DisplayLocale::Zh => "primary",
                "en" if effective == DisplayLocale::En => "primary",
                _ => "default",
            };
            PanelCardButton::new(label, value, kind)
        })
        .collect::<Vec<_>>();
    bridge.cards.panel_card(&PanelCardInput {
        locale: effective,
        title: &title,
        markdown: &body,
        buttons: &buttons,
    })
}

pub(crate) async fn handle(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let (effective, _profile_default, _source) = bridge.display_locale_source(&scope).await;
    let trimmed = args.trim();
    if trimmed.is_empty() {
        let (_, body) = language_body(bridge, &scope).await;
        return CommandOutcome::reply(body).with_card(language_card(bridge, &scope).await);
    }

    let locale_change =
        if trimmed.eq_ignore_ascii_case("reset") || trimmed.eq_ignore_ascii_case("default") {
            Some(None)
        } else {
            DisplayLocale::parse(trimmed).map(Some)
        };
    let Some(locale_change) = locale_change else {
        return CommandOutcome::reply(t(effective, "language.invalid", &[("value", trimmed)]));
    };

    if let Err(error) = super::update_scope_settings(bridge, &scope, |settings| {
        settings.display_locale = locale_change;
    })
    .await
    {
        return CommandOutcome::reply(t(effective, "language.invalid", &[("value", &error)]));
    }
    let locale = bridge.display_locale_for_scope(&scope).await;
    let (status, effect) = match locale_change {
        Some(locale) => (
            t(
                locale,
                "language.updated",
                &[("locale", locale.native_name())],
            ),
            CommandEffect::LanguageChanged {
                scope: scope.clone(),
                locale,
            },
        ),
        None => (
            t(
                locale,
                "language.reset",
                &[("locale", locale.native_name())],
            ),
            CommandEffect::LanguageChanged {
                scope: scope.clone(),
                locale,
            },
        ),
    };
    CommandOutcome::applied(status, effect).with_card(language_card(bridge, &scope).await)
}

pub(crate) async fn handle_card_action(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    action: &str,
    card_context: Option<&CardActionContext>,
) -> Option<String> {
    let locale_change = match action {
        "lang:zh" => Some(Some(DisplayLocale::Zh)),
        "lang:en" => Some(Some(DisplayLocale::En)),
        "lang:reset" => Some(None),
        _ => None,
    }?;
    if let Err(error) = super::update_scope_settings(bridge, scope, |settings| {
        settings.display_locale = locale_change;
    })
    .await
    {
        let locale = bridge.display_locale_for_scope(scope).await;
        return Some(t(locale, "language.invalid", &[("value", &error)]));
    }
    let locale = bridge.display_locale_for_scope(scope).await;
    let card = language_card(bridge, scope).await;
    let updated = if let Some(message_id) = card_context
        .and_then(|context| context.open_message_id.as_deref())
        .filter(|id| !id.is_empty())
    {
        bridge
            .transport
            .update_card_message(message_id, &card)
            .await
            .is_ok()
    } else {
        false
    };
    if !updated {
        let chat_id = scope.split(':').next().unwrap_or(scope);
        let _ =
            crate::application::reply::send_card(&*bridge.transport, scope, chat_id, None, &card)
                .await;
    }
    Some(match locale_change {
        Some(locale) => t(
            locale,
            "language.updated",
            &[("locale", locale.native_name())],
        ),
        None => t(
            locale,
            "language.reset",
            &[("locale", locale.native_name())],
        ),
    })
}
