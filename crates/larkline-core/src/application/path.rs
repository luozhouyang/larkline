//! Path policy: tilde expansion and `/cd` target validation.

use std::fs;
use std::path::{Path, PathBuf};

/// Validate and canonicalize a `/cd` argument.
///
/// Accepts an absolute path or the TS-style `~` / `~/<subpath>` form (expanded
/// with the current user's home). The path must exist and be a directory.
/// Returns the canonical path (symlinks and `..` resolved) on success, or a
/// user-facing message on failure.
pub fn validate_cd_target(input: &str) -> Result<PathBuf, String> {
    validate_cd_target_with_home(input, home_directory().as_deref())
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
pub fn expand_tilde_with_home(input: &str, home: Option<&Path>) -> Result<PathBuf, String> {
    let input = input.trim();
    if input == "~" {
        return home
            .map(Path::to_path_buf)
            .ok_or_else(|| "无法定位用户主目录，请使用绝对路径。".to_string());
    }
    if let Some(rest) = input.strip_prefix("~/") {
        let Some(home) = home else {
            return Err("无法定位用户主目录，请使用绝对路径。".to_string());
        };
        return Ok(home.join(rest));
    }
    if input.starts_with('~') {
        return Err(format!(
            "请使用绝对路径，或 `~/xxx` 表示 home 下的子路径：`{input}`"
        ));
    }
    Ok(PathBuf::from(input))
}

/// [`validate_cd_target`] with an explicit home, for tests.
pub fn validate_cd_target_with_home(input: &str, home: Option<&Path>) -> Result<PathBuf, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("用法：`/cd <绝对路径>` 或 `/cd ~/子路径`".to_string());
    }
    let expanded = expand_tilde_with_home(input, home)?;
    if !expanded.is_absolute() {
        return Err(format!(
            "请使用绝对路径，或 `~/xxx` 表示 home 下的子路径：`{input}`"
        ));
    }

    let canonical = fs::canonicalize(&expanded)
        .map_err(|_| format!("工作目录不存在或不可访问：`{}`", expanded.display()))?;
    if !canonical.is_dir() {
        return Err(format!("路径不是目录：`{}`", canonical.display()));
    }
    Ok(canonical)
}
