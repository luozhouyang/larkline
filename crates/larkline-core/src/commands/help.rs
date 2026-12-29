//! Data for the rendered `/help` command card, generated from the single
//! command registry so metadata cannot drift between dispatch and help.

use larkline_i18n::Localizer;

use larkline_contract::presentation::cards::{HelpCardEntry, HelpCardInput, HelpCardSection};

use super::registry::{self, CommandCategory, HelpEntrySpec};

/// Locale key for the plain-text fallback used when the help card cannot be
/// sent.
pub(crate) const HELP_FALLBACK_KEY: &str = "help.fallback";

fn entry(locale: Localizer, command: &str, help: HelpEntrySpec) -> HelpCardEntry {
    HelpCardEntry {
        command: command.to_string(),
        usage: locale.t(&help.usage_key(), &[]),
        description: locale.t(&help.description_key(), &[]),
    }
}

/// Structured command reference used by `/help`.
pub(crate) fn help_card_input(locale: Localizer) -> HelpCardInput {
    let sections = CommandCategory::ALL
        .into_iter()
        .map(|category| {
            let mut entries: Vec<HelpCardEntry> = registry::help_entries(category)
                .map(|(spec, help)| {
                    let display = help.display.unwrap_or(spec.name);
                    entry(locale, display, help)
                })
                .collect();
            if category == CommandCategory::Sessions {
                // `/new chat` remains a documented compatibility alias of `/new`.
                entries.insert(
                    0,
                    entry(
                        locale,
                        "/new chat",
                        HelpEntrySpec::display("/new chat", "new_chat"),
                    ),
                );
            }
            HelpCardSection {
                title: locale.t(category.section_title_key(), &[]),
                icon: category.section_icon().to_string(),
                expanded: category.expanded(),
                entries,
            }
        })
        .collect();
    HelpCardInput {
        title: locale.t("help.title", &[]),
        subtitle: locale.t("help.subtitle", &[]),
        sections,
        notes: vec![
            locale.t("help.notes.provider_commands", &[]),
            locale.t("help.notes.slash_forwarding", &[]),
        ],
        locale,
    }
}
