//! Saved project model (pure domain type; file storage lives in persistence).

use serde::{Deserialize, Serialize};

/// Maximum project name length, in Unicode scalar values.
pub const MAX_PROJECT_NAME_CHARS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectEntry {
    pub name: String,
    pub path: String,
    pub realpath: String,
    pub updated_at: u64,
}

/// Whether `name` is a valid saved project name.
pub fn is_valid_project_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && trimmed == name
        && name != "."
        && name != ".."
        && name.chars().count() <= MAX_PROJECT_NAME_CHARS
        && !name.chars().any(|character| character.is_control())
        && !name.contains('/')
        && !name.contains('\\')
}

/// Error returned when a saved project name is invalid.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid project name: {name:?} (must be 1..={MAX_PROJECT_NAME_CHARS} characters, no path separators or control characters)"
)]
pub struct ProjectNameError {
    pub name: String,
}

/// Validate a project name, returning a user-facing error when invalid.
pub fn validate_project_name(name: &str) -> Result<(), ProjectNameError> {
    if is_valid_project_name(name) {
        Ok(())
    } else {
        Err(ProjectNameError {
            name: name.to_string(),
        })
    }
}
