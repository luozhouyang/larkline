//! Display localization backed by `rust-i18n`.
//!
//! All user-visible strings live in keyed locale resources under `locales/`.
//! `Localizer` is a cheap, per-scope handle that resolves the effective locale
//! once for a request/render boundary and formats messages from stable keys.

use serde::{Deserialize, Serialize};

rust_i18n::i18n!("locales", fallback = "zh");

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

    /// Look up `key` in the active locale and interpolate `{name}` args.
    pub fn t(self, key: &str, args: &[(&str, &str)]) -> String {
        t(self.locale, key, args)
    }

    /// Look up `key` with already-formatted owned args (used by [`tr!`]).
    pub fn t_strings(self, key: &str, args: &[(&str, String)]) -> String {
        let template = lookup(self.locale, key);
        interpolate_strings(&template, args)
    }

    /// Look up a static label with no interpolation.
    pub fn label(self, key: &str) -> String {
        label(self.locale, key)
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

/// Key + formatted argument pairs helper. Expands to a localized `String`.
#[macro_export]
macro_rules! tr {
    ($locale:expr, $key:expr $(, $name:ident = $value:expr)* $(,)?) => {{
        let __args: &[(&str, String)] = &[
            $( (stringify!($name), format!("{}", $value)) ),*
        ];
        $crate::Localizer::t_strings($locale, $key, __args)
    }};
}

fn lookup(locale: DisplayLocale, key: &str) -> String {
    crate::_rust_i18n_try_translate(locale.code(), key)
        .map(|value| value.into_owned())
        .unwrap_or_else(|| key.to_string())
}

/// Whether `key` exists in the active locale (or its configured fallback).
pub fn has_key(locale: DisplayLocale, key: &str) -> bool {
    crate::_rust_i18n_try_translate(locale.code(), key).is_some()
}

pub fn t(locale: DisplayLocale, key: &str, args: &[(&str, &str)]) -> String {
    let template = lookup(locale, key);
    interpolate(&template, args)
}

fn interpolate(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (name, value) in args {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

fn interpolate_strings(template: &str, args: &[(&str, String)]) -> String {
    let mut out = template.to_string();
    for (name, value) in args {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

/// Localize a static label, falling back to the key when no catalog entry
/// exists.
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
    fn translates_keyed_messages_and_interpolates() {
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
        assert_eq!(
            tr!(Localizer::en(), "language.updated", locale = "English").as_str(),
            "Display language set to English."
        );
    }

    #[test]
    fn missing_keys_return_the_key_instead_of_empty_text() {
        assert_eq!(Localizer::en().t("missing.key", &[]), "missing.key");
        assert!(!has_key(DisplayLocale::En, "missing.key"));
        assert!(has_key(DisplayLocale::Zh, "language.title"));
        assert!(has_key(DisplayLocale::En, "language.title"));
    }

    #[test]
    fn locale_resources_use_keyed_messages_with_parity() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("locales");
        let mut seen = std::collections::BTreeSet::new();
        let mut count = 0usize;
        for entry in std::fs::read_dir(&dir).expect("locales dir") {
            let path = entry.expect("locale entry").path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let data: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).expect("read locale"))
                    .expect("valid locale json");
            assert_eq!(
                data.get("_version").and_then(serde_json::Value::as_u64),
                Some(2),
                "{}",
                path.display()
            );
            for (key, value) in data.as_object().expect("locale object") {
                if key == "_version" {
                    continue;
                }
                assert!(
                    key.bytes().all(|b| b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || b == b'.'
                        || b == b'_')
                        && key.contains('.'),
                    "non-semantic key {key:?} in {}",
                    path.display()
                );
                assert!(
                    !key.chars().any(is_han),
                    "Chinese key {key:?} in {}",
                    path.display()
                );
                assert!(
                    seen.insert(key.clone()),
                    "duplicate key {key:?} in {}",
                    path.display()
                );
                let zh = value
                    .get("zh")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_else(|| panic!("missing zh for {key}"));
                let en = value
                    .get("en")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_else(|| panic!("missing en for {key}"));
                for (lang, text) in [("zh", zh), ("en", en)] {
                    if let Some(ch) = forbidden_locale_symbol(text) {
                        panic!(
                            "emoji/symbol U+{:04X} in locale {key} ({lang}): {text}; \
                             use a CardKit standard_icon component instead",
                            ch as u32
                        );
                    }
                }
                let placeholders = |text: &str| -> std::collections::BTreeSet<String> {
                    let mut names = std::collections::BTreeSet::new();
                    let bytes = text.as_bytes();
                    let mut i = 0usize;
                    while i < bytes.len() {
                        if bytes[i] == b'{'
                            && let Some(rel) = text[i + 1..].find('}')
                        {
                            let name = &text[i + 1..i + 1 + rel];
                            assert!(!name.is_empty(), "empty placeholder in {key}: {text}");
                            names.insert(name.to_string());
                            i += rel + 2;
                            continue;
                        }
                        i += 1;
                    }
                    names
                };
                assert_eq!(
                    placeholders(zh),
                    placeholders(en),
                    "placeholder mismatch for {key}"
                );
                assert!(
                    !zh.contains("{}") && !en.contains("{}"),
                    "positional placeholder for {key}"
                );
                count += 1;
            }
        }
        assert!(
            count > 100,
            "expected a substantial locale catalog, got {count}"
        );
    }

    fn is_han(c: char) -> bool {
        ('\u{4e00}'..='\u{9fff}').contains(&c)
    }

    fn forbidden_locale_symbol(text: &str) -> Option<char> {
        text.chars().find(|&ch| match ch {
            // Directional arrows are plain typography used inside sentences.
            '←' | '→' => false,
            _ => {
                let cp = ch as u32;
                matches!(
                    cp,
                    0x2190..=0x21FF
                        | 0x2300..=0x23FF
                        | 0x25A0..=0x25FF
                        | 0x2600..=0x27BF
                        | 0x2B00..=0x2BFF
                        | 0x1F000..=0x1FAFF
                        | 0xFE0F
                        | 0x200D
                        | 0x20E3
                )
            }
        })
    }

    #[test]
    fn locale_emoji_guard_allows_directional_arrows() {
        assert_eq!(forbidden_locale_symbol("← 当前 →"), None);
        assert!(forbidden_locale_symbol("↩️ Undo").is_some());
        assert!(forbidden_locale_symbol("✅ done").is_some());
        assert!(forbidden_locale_symbol("✓ done").is_some());
    }

    #[test]
    fn localizer_wraps_locale_and_delegates() {
        let en = Localizer::en();
        assert_eq!(en.locale(), DisplayLocale::En);
        assert_eq!(en.label("language.title"), "Display language");
        assert_eq!(Localizer::default(), Localizer::zh());
        assert_eq!(Localizer::from(DisplayLocale::Zh), Localizer::zh());
    }
}
