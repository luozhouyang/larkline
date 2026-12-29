//! Small, dependency-light display localization layer.
//!
//! `larkline-i18n` owns two related concerns:
//! * a keyed message catalog (`t`) backed by `locales/zh.json` and
//!   `locales/en.json`;
//! * source-text phrase entries in the same locale resources for message
//!   boundaries that still receive rendered Chinese UI text.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DisplayLocale {
    #[default]
    Zh,
    En,
}

impl DisplayLocale {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "zh" | "zh-cn" | "zh_cn" | "中文" | "chinese" => Some(Self::Zh),
            "en" | "en-us" | "en_us" | "english" | "英文" => Some(Self::En),
            _ => None,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Zh => "zh",
            Self::En => "en",
        }
    }

    pub fn native_name(self) -> &'static str {
        match self {
            Self::Zh => "中文",
            Self::En => "English",
        }
    }

    pub fn is_zh(self) -> bool {
        matches!(self, Self::Zh)
    }
}

/// Resolved display language for one render / request boundary.
///
/// `Localizer` is a cheap `Copy` handle. Application and adapter code should
/// resolve it once for a scope (see `CoreRuntime::localizer_for_scope`) and
/// pass this handle down instead of repeatedly resolving configuration or
/// threading a raw locale enum through every rendering helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Localizer {
    locale: DisplayLocale,
}

impl Localizer {
    pub const fn new(locale: DisplayLocale) -> Self {
        Self { locale }
    }

    pub const fn zh() -> Self {
        Self::new(DisplayLocale::Zh)
    }

    pub const fn en() -> Self {
        Self::new(DisplayLocale::En)
    }

    pub const fn locale(self) -> DisplayLocale {
        self.locale
    }

    pub fn native_name(self) -> &'static str {
        self.locale.native_name()
    }

    pub fn t(self, key: &str, args: &[(&str, &str)]) -> String {
        t(self.locale, key, args)
    }

    pub fn label(self, key: &str) -> String {
        label(self.locale, key)
    }

    /// Translate Larkline-authored UI text using the unified locale catalog.
    pub fn text(self, source: &str) -> String {
        translate_text(self.locale, source)
    }
}

impl Default for Localizer {
    fn default() -> Self {
        Self::zh()
    }
}

impl From<DisplayLocale> for Localizer {
    fn from(locale: DisplayLocale) -> Self {
        Self::new(locale)
    }
}

static ZH_CATALOG: LazyLock<HashMap<String, String>> =
    LazyLock::new(|| parse_catalog(include_str!("../locales/zh.json")));
static EN_CATALOG: LazyLock<HashMap<String, String>> =
    LazyLock::new(|| parse_catalog(include_str!("../locales/en.json")));
static SOURCE_PHRASES: LazyLock<Vec<(String, String)>> = LazyLock::new(|| {
    let mut phrases: Vec<(String, String)> = EN_CATALOG
        .iter()
        .filter(|(source, target)| source.chars().any(is_han) && source != target)
        .map(|(source, target)| (source.clone(), target.clone()))
        .collect();
    // Longest match first so complete sentences win over short fragments.
    phrases.sort_by(|a, b| b.0.chars().count().cmp(&a.0.chars().count()));
    phrases
});

fn is_han(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c)
}

fn parse_catalog(source: &str) -> HashMap<String, String> {
    serde_json::from_str(source).unwrap_or_default()
}

pub fn t(locale: DisplayLocale, key: &str, args: &[(&str, &str)]) -> String {
    let template = match locale {
        DisplayLocale::Zh => ZH_CATALOG.get(key).or_else(|| EN_CATALOG.get(key)),
        DisplayLocale::En => EN_CATALOG.get(key).or_else(|| ZH_CATALOG.get(key)),
    }
    .cloned()
    .unwrap_or_else(|| key.to_string());
    interpolate(&template, args)
}

fn interpolate(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (name, value) in args {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

/// Translate Larkline-authored UI text using the registered locale resources.
///
/// Only use this for strings authored by Larkline itself. Never pass model
/// output, tool output, user text, file contents or provider errors here.
pub fn translate_text(locale: DisplayLocale, text: &str) -> String {
    if locale == DisplayLocale::Zh || text.is_empty() {
        return text.to_string();
    }
    let mut out = text.to_string();
    for (source, target) in SOURCE_PHRASES.iter() {
        if out.contains(source.as_str()) {
            out = out.replace(source.as_str(), target.as_str());
        }
    }
    out = out
        .replace('（', " (")
        .replace('）', ")")
        .replace('：', ": ")
        .replace('，', ", ")
        .replace('。', ".")
        .replace('；', "; ");
    out
}

/// Localize a static label, falling back to the key when no catalog entry
/// exists. This is intended for new UI code.
pub fn label(locale: DisplayLocale, key: &str) -> String {
    t(locale, key, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_aliases_and_defaults_to_chinese() {
        assert_eq!(DisplayLocale::default(), DisplayLocale::Zh);
        assert_eq!(DisplayLocale::parse("zh-CN"), Some(DisplayLocale::Zh));
        assert_eq!(DisplayLocale::parse("中文"), Some(DisplayLocale::Zh));
        assert_eq!(DisplayLocale::parse("en_us"), Some(DisplayLocale::En));
        assert_eq!(DisplayLocale::parse("English"), Some(DisplayLocale::En));
        assert_eq!(DisplayLocale::parse("fr"), None);
    }

    #[test]
    fn translates_core_keys_and_interpolates() {
        assert_eq!(label(DisplayLocale::Zh, "language.title"), "展示语言");
        assert_eq!(
            label(DisplayLocale::En, "language.title"),
            "Display language"
        );
        assert_eq!(
            t(
                DisplayLocale::En,
                "language.updated",
                &[("locale", "English")]
            ),
            "Display language set to English."
        );
    }

    #[test]
    fn source_translation_is_noop_for_zh() {
        assert_eq!(
            translate_text(DisplayLocale::Zh, "当前 cwd：/tmp"),
            "当前 cwd：/tmp"
        );
        assert!(translate_text(DisplayLocale::En, "当前 cwd：/tmp").contains("Current cwd"));
    }

    #[test]
    fn localizer_wraps_locale_and_delegates() {
        let en = Localizer::en();
        assert_eq!(en.locale(), DisplayLocale::En);
        assert_eq!(en.label("language.title"), "Display language");
        assert!(en.text("当前 cwd：/tmp").contains("Current cwd"));
        assert_eq!(Localizer::default(), Localizer::zh());
        assert_eq!(Localizer::from(DisplayLocale::Zh), Localizer::zh());
    }

    #[test]
    fn keyed_catalogs_have_identical_keys() {
        let zh: std::collections::BTreeSet<_> = ZH_CATALOG.keys().cloned().collect();
        let en: std::collections::BTreeSet<_> = EN_CATALOG.keys().cloned().collect();
        assert_eq!(zh, en);
        assert!(!zh.is_empty());
    }

    #[test]
    fn english_source_translation_keeps_handles_and_removes_known_chinese() {
        let translated = translate_text(
            DisplayLocale::En,
            "✓ 会话模型已更新为 `gpt-5`（下一次运行生效，未中断当前任务）",
        );
        assert!(
            !translated
                .chars()
                .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "{translated}"
        );
    }
}
