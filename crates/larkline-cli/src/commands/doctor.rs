//! `larkline doctor` — pre-flight diagnosis.
//!
//! Every check is independent and reports a concrete next step. Exit status is
//! non-zero when any check fails, so CI and scripts can gate on it.

use std::path::Path;

use larkline_core::{AgentKind, ProfileConfig};

use crate::context::{AgentPreflight, AppContext, PreflightError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug)]
struct Check {
    name: String,
    status: Status,
    detail: String,
}

impl Check {
    fn ok(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: Status::Ok,
            detail: detail.into(),
        }
    }

    fn warn(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: Status::Warn,
            detail: detail.into(),
        }
    }

    fn fail(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: Status::Fail,
            detail: detail.into(),
        }
    }
}

pub fn execute(ctx: &AppContext) -> anyhow::Result<()> {
    let mut checks = Vec::new();
    checks.push(check_home(&ctx.root_dir));

    let config_exists = ctx.config_file.exists();
    checks.push(if config_exists {
        Check::ok("config", ctx.config_file.display().to_string())
    } else {
        Check::warn(
            "config",
            format!(
                "{} not found; run `larkline profile create`",
                ctx.config_file.display()
            ),
        )
    });

    if ctx.root.profiles.is_empty() {
        checks.push(Check::fail("profiles", "no profiles configured"));
    } else {
        checks.push(Check::ok(
            "profiles",
            format!(
                "{} configured: {}",
                ctx.root.profiles.len(),
                ctx.root
                    .profiles
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }

    let active = ctx.profile_name();
    match ctx.profile() {
        None => checks.push(Check::fail(
            "active profile",
            format!("{active} does not exist"),
        )),
        Some(profile) => {
            checks.push(Check::ok("active profile", active));
            match profile.app() {
                Some(app) if !app.id.is_empty() => {
                    checks.push(Check::ok("app id", &app.id));
                }
                _ => checks.push(Check::fail("app id", "missing accounts.app.id")),
            }
            if !profile.is_complete() {
                checks.push(Check::fail(
                    "credentials",
                    "accounts.app.secret is missing or empty",
                ));
            } else {
                match ctx.app_secret() {
                    Ok(secret) if !secret.is_empty() => {
                        checks.push(Check::ok("keystore", "app secret decrypts"));
                    }
                    Ok(_) => checks.push(Check::fail("keystore", "app secret is empty")),
                    Err(err) => checks.push(Check::fail("keystore", err.to_string())),
                }
            }

            checks.extend(collect_agent_checks(profile, |kind| {
                crate::context::preflight_agent_for_profile(Some(profile), kind)
            }));
        }
    }

    match larkline_agent::resolve_executable("lark-cli") {
        Ok(found) => checks.push(Check::ok("lark-cli", found.path.display().to_string())),
        Err(_) => checks.push(Check::warn(
            "lark-cli",
            "not found on PATH; in-chat /commands and user-identity tools will be unavailable",
        )),
    }

    let failures = checks.iter().filter(|c| c.status == Status::Fail).count();
    let warnings = checks.iter().filter(|c| c.status == Status::Warn).count();

    println!("larkline doctor\n");
    for check in &checks {
        let mark = match check.status {
            Status::Ok => "✓",
            Status::Warn => "!",
            Status::Fail => "✗",
        };
        println!("  {mark} {:<15} {}", check.name, check.detail);
    }
    println!(
        "\n{} check(s): {} ok, {} warning, {} failure",
        checks.len(),
        checks.len() - failures - warnings,
        warnings,
        failures
    );

    if failures > 0 {
        anyhow::bail!("{failures} problem(s) found");
    }
    Ok(())
}

/// Default agent first, then every other enabled agent. The default check is
/// fatal on failure; other enabled agents only warn.
fn agent_check_order(profile: &ProfileConfig) -> Vec<(AgentKind, bool)> {
    let default = profile.default_agent();
    let mut kinds = vec![default];
    for kind in profile.enabled_agents() {
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    kinds
        .into_iter()
        .map(|kind| (kind, kind == default))
        .collect()
}

fn collect_agent_checks(
    profile: &ProfileConfig,
    mut probe: impl FnMut(AgentKind) -> Result<AgentPreflight, PreflightError>,
) -> Vec<Check> {
    agent_check_order(profile)
        .into_iter()
        .map(|(kind, is_default)| agent_check(kind, is_default, probe(kind)))
        .collect()
}

fn agent_check(
    kind: AgentKind,
    is_default: bool,
    result: Result<AgentPreflight, PreflightError>,
) -> Check {
    let name = format!("agent:{}", kind.binary_name());
    match result {
        Ok(preflight) => {
            let mut detail = format!(
                "{} ({}) -> {} [{}]",
                kind.display_name(),
                kind.binary_name(),
                preflight.binary.display(),
                preflight.version
            );
            if kind == AgentKind::Opencode {
                if preflight.acp_supported == Some(true) {
                    detail.push_str(" · ACP supported");
                } else {
                    detail.push_str(" · ACP unsupported");
                }
            }
            Check::ok(name, detail)
        }
        Err(err) => {
            let mut detail = format!("{} ({}) {err}", kind.display_name(), kind.binary_name());
            if kind == AgentKind::Opencode {
                detail.push_str("；登录问题请在终端运行 `opencode auth login`");
            }
            if is_default {
                Check::fail(name, format!("default agent: {detail}"))
            } else {
                Check::warn(name, detail)
            }
        }
    }
}

fn check_home(root: &Path) -> Check {
    let result = std::fs::create_dir_all(root)
        .and_then(|_| std::fs::metadata(root))
        .and_then(|meta| {
            if meta.is_dir() {
                Ok(())
            } else {
                Err(std::io::Error::other("not a directory"))
            }
        });
    match result {
        Ok(()) => Check::ok("home", root.display().to_string()),
        Err(err) => Check::fail("home", format!("{}: {err}", root.display())),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use larkline_core::AgentsConfig;
    use std::time::Duration;

    fn profile_with(default: AgentKind, enabled: Vec<AgentKind>) -> ProfileConfig {
        ProfileConfig {
            agent_kind: default,
            agents: Some(AgentsConfig {
                enabled: Some(enabled),
                binaries: None,
                ..Default::default()
            }),
            ..ProfileConfig::default()
        }
    }

    #[test]
    fn doctor_checks_default_and_other_enabled_agents() {
        let dir = tempfile::tempdir().unwrap();
        let opencode = crate::context::write_executable_script(
            dir.path(),
            "opencode",
            r#"
if [ "$1" = "--version" ]; then echo "opencode 1.2.3"; exit 0; fi
if [ "$1" = "acp" ] && [ "$2" = "--help" ]; then echo "usage: acp"; exit 0; fi
exit 2
"#,
        );
        let missing = dir.path().join("missing-claude");
        let profile = profile_with(
            AgentKind::Opencode,
            vec![AgentKind::Opencode, AgentKind::Claude],
        );
        let timeout = Duration::from_secs(10);
        let checks = collect_agent_checks(&profile, |kind| match kind {
            AgentKind::Opencode => crate::context::preflight_binary(kind, &opencode, timeout),
            _ => crate::context::preflight_binary(kind, &missing, timeout),
        });

        assert_eq!(checks.len(), 2, "{checks:?}");
        assert_eq!(checks[0].name, "agent:opencode");
        assert_eq!(checks[0].status, Status::Ok);
        assert!(
            checks[0].detail.contains("OpenCode"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0].detail.contains("opencode 1.2.3"),
            "{}",
            checks[0].detail
        );
        assert!(checks[0].detail.contains(&opencode.display().to_string()));
        assert!(checks[0].detail.contains("ACP supported"));

        assert_eq!(checks[1].name, "agent:claude");
        assert_eq!(checks[1].status, Status::Warn);
        assert!(
            checks[1].detail.contains("Claude Code"),
            "{}",
            checks[1].detail
        );
        assert!(
            checks[1].detail.contains("does not exist"),
            "{}",
            checks[1].detail
        );
    }

    #[test]
    fn doctor_fails_default_opencode_without_acp() {
        let dir = tempfile::tempdir().unwrap();
        let no_acp = crate::context::write_executable_script(
            dir.path(),
            "opencode-no-acp",
            r#"
if [ "$1" = "--version" ]; then echo "opencode 1.2.3"; exit 0; fi
echo "acp: unknown command" >&2
exit 1
"#,
        );
        let profile = profile_with(AgentKind::Opencode, vec![AgentKind::Opencode]);
        let timeout = Duration::from_secs(10);
        let checks = collect_agent_checks(&profile, |kind| {
            crate::context::preflight_binary(kind, &no_acp, timeout)
        });
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].name, "agent:opencode");
        assert_eq!(checks[0].status, Status::Fail);
        assert!(
            checks[0].detail.contains("default agent"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0].detail.contains("acp --help"),
            "{}",
            checks[0].detail
        );
    }

    #[test]
    fn doctor_uses_profile_agents_binaries_override() {
        let dir = tempfile::tempdir().unwrap();
        let opencode = crate::context::write_executable_script(
            dir.path(),
            "custom-opencode",
            r#"
if [ "$1" = "--version" ]; then echo "opencode 9.9.9"; exit 0; fi
if [ "$1" = "acp" ] && [ "$2" = "--help" ]; then echo "usage: acp"; exit 0; fi
exit 2
"#,
        );
        let mut profile = profile_with(AgentKind::Opencode, vec![AgentKind::Opencode]);
        profile.agents.as_mut().unwrap().binaries = Some(std::collections::BTreeMap::from([(
            AgentKind::Opencode,
            opencode.to_string_lossy().into_owned(),
        )]));
        let checks = collect_agent_checks(&profile, |kind| {
            crate::context::preflight_agent_for_profile(Some(&profile), kind)
        });
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, Status::Ok, "{checks:?}");
        assert!(
            checks[0].detail.contains("opencode 9.9.9"),
            "{}",
            checks[0].detail
        );
        assert!(checks[0].detail.contains(&opencode.display().to_string()));
        assert!(checks[0].detail.contains("ACP supported"));
    }

    #[test]
    fn doctor_fails_missing_default_and_warns_missing_non_default() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nowhere");
        let timeout = Duration::from_secs(10);
        let profile = profile_with(
            AgentKind::Codex,
            vec![AgentKind::Codex, AgentKind::Opencode],
        );
        let checks = collect_agent_checks(&profile, |kind| {
            crate::context::preflight_binary(kind, &missing, timeout)
        });
        assert_eq!(checks[0].name, "agent:codex");
        assert_eq!(checks[0].status, Status::Fail);
        assert_eq!(checks[1].name, "agent:opencode");
        assert_eq!(checks[1].status, Status::Warn);
    }
}
