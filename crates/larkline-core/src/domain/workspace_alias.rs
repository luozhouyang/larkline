//! Scoped workspace-alias key helpers shared by command use cases.

use std::collections::BTreeMap;

/// Separator used inside scoped alias keys (`profile\x1fowner\x1fscope\x1fname`).
pub const WORKSPACE_NAME_SEPARATOR: char = '\u{1f}';

pub fn scoped_alias_name<'a>(profile: &str, scope: &str, key: &'a str) -> Option<&'a str> {
    let rest = key.strip_prefix(profile)?;
    let rest = rest.strip_prefix(WORKSPACE_NAME_SEPARATOR)?;
    let (_owner, rest) = rest.split_once(WORKSPACE_NAME_SEPARATOR)?;
    let (key_scope, name) = rest.split_once(WORKSPACE_NAME_SEPARATOR)?;
    (key_scope == scope && !name.is_empty()).then_some(name)
}

pub fn scoped_workspace_prefix(profile: &str, owner: Option<&str>, scope: &str) -> String {
    format!(
        "{profile}{WORKSPACE_NAME_SEPARATOR}{}{WORKSPACE_NAME_SEPARATOR}{scope}{WORKSPACE_NAME_SEPARATOR}",
        owner.unwrap_or("owner-unknown")
    )
}

pub fn scoped_workspace_key(profile: &str, owner: Option<&str>, scope: &str, name: &str) -> String {
    format!("{}{name}", scoped_workspace_prefix(profile, owner, scope))
}

/// Candidate keys for one scoped alias, given the named-alias map.
pub fn scoped_alias_keys(
    named: &BTreeMap<String, String>,
    profile: &str,
    owner: Option<&str>,
    scope: &str,
    name: &str,
) -> Vec<String> {
    let mut keys = vec![
        scoped_workspace_key(profile, owner, scope, name),
        scoped_workspace_key(profile, None, scope, name),
    ];
    keys.dedup();
    for key in named.keys() {
        if scoped_alias_name(profile, scope, key.as_str()) == Some(name) && !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    keys
}
