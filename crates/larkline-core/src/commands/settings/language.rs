//! `/lang`: inspect or change the display language for the current scope.

use std::sync::Arc;

use larkline_i18n::{DisplayLocale, Localizer};
use serde_json::json;

use crate::chat::{CoreRuntime, scope_key};
use crate::commands::{CommandEffect, CommandOutcome};
use larkline_contract::model::action::CardActionContext;
use larkline_contract::presentation::cards::{PanelCardButton, PanelCardInput};
use larkline_kernel::domain::message::InboundMessage;

/// Resolve the scope once at the command / message boundary and render the
/// language summary with that localizer.
async fn language_snapshot(bridge: &Arc<CoreRuntime>, scope: &str) -> (Localizer, String) {
    let resolution = bridge.locale_for_scope(scope).await;
    let localizer = resolution.localizer;
    let source_label = match resolution.source {
        crate::chat::locale::LocaleSource::Scope => localizer.t("language.source_scope", &[]),
        crate::chat::locale::LocaleSource::Profile => localizer.t("language.source_profile", &[]),
    };
    let body = format!(
        "{}\n{}\n{}\n{}\n{}",
        localizer.t("language.current", &[("locale", localizer.native_name())]),
        localizer.t(
            "language.profile_default",
            &[("locale", resolution.profile_default.native_name())]
        ),
        localizer.t("language.source", &[("source", &source_label)]),
        localizer.t("language.hint", &[]),
        localizer.t("language.usage", &[]),
    );
    (localizer, body)
}

fn language_card(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    localizer: Localizer,
    body: &str,
) -> larkline_kernel::domain::card::RenderedCard {
    let title = localizer.t("language.title", &[]);
    let buttons = ["zh", "en", "reset"]
        .into_iter()
        .map(|code| {
            let action = format!("lang:{code}");
            let label = match code {
                "zh" => localizer.t("language.button_zh", &[]),
                "en" => localizer.t("language.button_en", &[]),
                _ => localizer.t("language.button_reset", &[]),
            };
            let token = bridge.callback_token_for(scope, &action);
            let value = json!({
                "__bridge_cb": true,
                "action": action,
                "scope": scope,
                "token": token,
            });
            let kind = match code {
                "zh" if localizer.locale() == DisplayLocale::Zh => "primary",
                "en" if localizer.locale() == DisplayLocale::En => "primary",
                _ => "default",
            };
            PanelCardButton::new(label, value, kind)
        })
        .collect::<Vec<_>>();
    bridge.cards.panel_card(&PanelCardInput {
        locale: localizer,
        title: &title,
        markdown: body,
        buttons: &buttons,
    })
}

pub(crate) async fn handle(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let (localizer, body) = language_snapshot(bridge, &scope).await;
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return CommandOutcome::reply(body.clone())
            .with_card(language_card(bridge, &scope, localizer, &body));
    }

    let locale_change =
        if trimmed.eq_ignore_ascii_case("reset") || trimmed.eq_ignore_ascii_case("default") {
            Some(None)
        } else {
            DisplayLocale::parse(trimmed).map(Some)
        };
    let Some(locale_change) = locale_change else {
        return CommandOutcome::reply(localizer.t("language.invalid", &[("value", trimmed)]));
    };

    if let Err(error) = super::update_scope_settings(bridge, &scope, |settings| {
        settings.display_locale = locale_change;
    })
    .await
    {
        return CommandOutcome::reply(localizer.t("language.invalid", &[("value", &error)]));
    }
    let (localizer, body) = language_snapshot(bridge, &scope).await;
    let (status, locale) = match locale_change {
        Some(locale) => (
            localizer.t("language.updated", &[("locale", localizer.native_name())]),
            locale,
        ),
        None => (
            localizer.t("language.reset", &[("locale", localizer.native_name())]),
            localizer.locale(),
        ),
    };
    CommandOutcome::applied(
        status,
        CommandEffect::LanguageChanged {
            scope: scope.clone(),
            locale,
        },
    )
    .with_card(language_card(bridge, &scope, localizer, &body))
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
        let localizer = bridge.localizer_for_scope(scope).await;
        return Some(localizer.t("language.invalid", &[("value", &error)]));
    }
    let (localizer, body) = language_snapshot(bridge, scope).await;
    let card = language_card(bridge, scope, localizer, &body);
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
            crate::presentation::reply::send_card(&*bridge.transport, scope, chat_id, None, &card)
                .await;
    }
    Some(match locale_change {
        Some(_) => localizer.t("language.updated", &[("locale", localizer.native_name())]),
        None => localizer.t("language.reset", &[("locale", localizer.native_name())]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_effect_preserves_concrete_locale() {
        let localizer = Localizer::en();
        assert_eq!(localizer.locale(), DisplayLocale::En);
        assert_eq!(
            localizer.t("language.updated", &[("locale", "English")]),
            "Display language set to English."
        );
    }
}
