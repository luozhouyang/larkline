//! Path policy: tilde expansion and `/cd` target validation.

use std::fs;
use std::path::{Path, PathBuf};

use larkline_i18n::Localizer;

/// Validate and canonicalize a `/cd` argument.
///
/// Accepts an absolute path or the TS-style `~` / `~/<subpath>` form (expanded
/// with the current user's home). The path must exist and be a directory.
/// Returns the canonical path (symlinks and `..` resolved) on success, or a
/// user-facing message on failure.
#[allow(dead_code)]
pub fn validate_cd_target(input: &str) -> Result<PathBuf, String> {
    validate_cd_target_with_locale(input, Localizer::default())
}

/// Localized variant of [`validate_cd_target`] for a resolved request scope.
pub fn validate_cd_target_with_locale(input: &str, locale: Localizer) -> Result<PathBuf, String> {
    validate_cd_target_with_home_and_locale(input, home_directory().as_deref(), locale)
}

/// The current user's home directory for `~` expansion.
pub fn home_directory() -> Option<PathBuf> {
    fn non_empty(value: std::ffi::OsString) -> Option<PathBuf> {
        let path = PathBuf::from(value);
        (!path.as_os_str().is_empty()).then_some(path)
    }
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE").and_then(non_empty) {
            return Some(profile);
        }
        if let (Some(drive), Some(tail)) =
            (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH"))
        {
            return Some(PathBuf::from(drive).join(tail));
        }
        None
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").and_then(non_empty)
    }
}

/// Expand a leading `~` / `~/…` with an explicitly supplied home directory.
///
/// Pure so the tilde contract is testable without mutating `HOME`; the real
/// `/cd` path calls [`validate_cd_target`], which uses [`home_directory`].
#[allow(dead_code)]
pub fn expand_tilde_with_home(input: &str, home: Option<&Path>) -> Result<PathBuf, String> {
    expand_tilde_with_home_and_locale(input, home, Localizer::default())
}

/// Localized variant of [`expand_tilde_with_home`].
pub fn expand_tilde_with_home_and_locale(
    input: &str,
    home: Option<&Path>,
    locale: Localizer,
) -> Result<PathBuf, String> {
    let input = input.trim();
    if input == "~" {
        return home
            .map(Path::to_path_buf)
            .ok_or_else(|| locale.t("chat.path.home_unavailable", &[]));
    }
    if let Some(rest) = input.strip_prefix("~/") {
        let Some(home) = home else {
            return Err(locale.t("chat.path.home_unavailable", &[]));
        };
        return Ok(home.join(rest));
    }
    if input.starts_with('~') {
        return Err(larkline_i18n::tr!(
            locale,
            "chat.path.absolute_or_tilde",
            input = input
        ));
    }
    Ok(PathBuf::from(input))
}

/// [`validate_cd_target`] with an explicit home, for tests.
#[allow(dead_code)]
pub fn validate_cd_target_with_home(input: &str, home: Option<&Path>) -> Result<PathBuf, String> {
    validate_cd_target_with_home_and_locale(input, home, Localizer::default())
}

/// Localized variant of [`validate_cd_target_with_home`].
pub fn validate_cd_target_with_home_and_locale(
    input: &str,
    home: Option<&Path>,
    locale: Localizer,
) -> Result<PathBuf, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err(locale.t("chat.path.cd_usage", &[]));
    }
    let expanded = expand_tilde_with_home_and_locale(input, home, locale)?;
    if !expanded.is_absolute() {
        return Err(larkline_i18n::tr!(
            locale,
            "chat.path.absolute_or_tilde",
            input = input
        ));
    }

    let canonical = fs::canonicalize(&expanded).map_err(|_| {
        larkline_i18n::tr!(locale, "chat.path.cwd_missing", path = expanded.display())
    })?;
    if !canonical.is_dir() {
        return Err(larkline_i18n::tr!(
            locale,
            "chat.path.not_directory",
            path = canonical.display()
        ));
    }
    Ok(canonical)
}
