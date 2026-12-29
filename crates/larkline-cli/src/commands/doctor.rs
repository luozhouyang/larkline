//! `larkline doctor` — pre-flight diagnosis.
//!
//! Every check is independent and reports a concrete next step. Exit status is
//! non-zero when any check fails, so CI and scripts can gate on it.

use std::path::Path;

use larkline_core::provider_catalog::ProviderCatalog;
use larkline_core::{AgentTransport, ProfileConfig, ProviderId};
use larkline_i18n::Localizer;
use larkline_persistence::sqlite::SqliteStore;

use crate::context::{AgentPreflight, AppContext, PreflightError};

/// Warn when the SQLite WAL grows beyond this size.
const WAL_WARN_BYTES: u64 = 64 * 1024 * 1024;

fn wal_warning_threshold_exceeded(wal_bytes: u64, threshold: u64) -> bool {
    wal_bytes >= threshold
}

fn vacuum_recommended(page_count: i64, freelist_count: i64) -> bool {
    page_count > 0 && freelist_count > 0 && (freelist_count as f64 / page_count as f64) >= 0.25
}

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

pub fn execute(ctx: &AppContext, strict: bool, json: bool) -> anyhow::Result<()> {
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

            checks.extend(provider_reference_checks(profile));
            checks.extend(collect_agent_checks(profile));
        }
    }

    match larkline_agent::resolve_executable("lark-cli") {
        Ok(found) => checks.push(Check::ok("lark-cli", found.path.display().to_string())),
        Err(_) => checks.push(Check::warn(
            "lark-cli",
            "not found on PATH; in-chat /commands and user-identity tools will be unavailable",
        )),
    }
    checks.push(check_runtime_store(ctx));
    checks.push(check_process_registry(ctx));

    let failures = failure_count(&checks, strict);
    let warnings = checks.iter().filter(|c| c.status == Status::Warn).count();
    let ok = checks.iter().filter(|c| c.status == Status::Ok).count();

    if json {
        let payload = serde_json::json!({
            "ok": failures == 0,
            "strict": strict,
            "checks": checks.iter().map(|check| serde_json::json!({
                "name": check.name,
                "status": match check.status {
                    Status::Ok => "ok",
                    Status::Warn => "warn",
                    Status::Fail => "fail",
                },
                "detail": check.detail,
            })).collect::<Vec<_>>(),
            "summary": {
                "total": checks.len(),
                "ok": ok,
                "warnings": warnings,
                "failures": failures,
            }
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!("larkline doctor\n");
        for check in &checks {
            let mark = match check.status {
                Status::Ok => "ok",
                Status::Warn => "warn",
                Status::Fail => "fail",
            };
            println!("  {mark:<4} {:<15} {}", check.name, check.detail);
        }
        println!(
            "\n{} check(s): {} ok, {} warning, {} failure",
            checks.len(),
            ok,
            warnings,
            failures
        );
    }

    if failures > 0 {
        anyhow::bail!("{failures} problem(s) found");
    }
    Ok(())
}

/// Default agent first, then every other enabled agent. The default check is
/// fatal on failure; other enabled agents only warn.
fn agent_check_order(profile: &ProfileConfig) -> Vec<(ProviderId, bool)> {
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

fn provider_reference_checks(profile: &ProfileConfig) -> Vec<Check> {
    ProviderCatalog::effective(profile)
        .unknown_references(profile)
        .into_iter()
        .map(|reference| {
            let detail = format!("{}: {}", reference.location, reference.detail);
            if reference.fatal {
                Check::fail("providers", detail)
            } else {
                Check::warn("providers", detail)
            }
        })
        .collect()
}

#[derive(Debug, Clone)]
struct TransportSpec {
    transport: AgentTransport,
    configured: bool,
    invalid: Option<String>,
}

fn profile_transport(profile: &ProfileConfig, kind: ProviderId) -> TransportSpec {
    let catalog = ProviderCatalog::effective(profile);
    let Some(definition) = catalog.get(&kind) else {
        return TransportSpec {
            transport: kind.default_transport(),
            configured: false,
            invalid: Some(format!("unknown provider `{kind}`")),
        };
    };
    let raw = profile
        .agents
        .as_ref()
        .and_then(|agents| agents.providers.as_ref())
        .and_then(|providers| providers.get(&kind))
        .and_then(|provider| provider.transport.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match raw {
        Some(value) => match AgentTransport::parse(value) {
            Some(transport) if definition.supports_transport(transport) => TransportSpec {
                transport,
                configured: true,
                invalid: None,
            },
            Some(_) => TransportSpec {
                transport: definition.transport,
                configured: true,
                invalid: Some(value.to_string()),
            },
            None => TransportSpec {
                transport: definition.transport,
                configured: true,
                invalid: Some(value.to_string()),
            },
        },
        None => TransportSpec {
            transport: definition.transport,
            configured: false,
            invalid: None,
        },
    }
}

fn collect_agent_checks(profile: &ProfileConfig) -> Vec<Check> {
    let locale = Localizer::new(profile.display_locale());
    agent_check_order(profile)
        .into_iter()
        .map(|(kind, is_default)| {
            let transport = profile_transport(profile, kind);
            let preflight = crate::context::preflight_agent_for_profile(Some(profile), kind);
            agent_check(profile, kind, is_default, transport, preflight, locale)
        })
        .collect()
}

fn agent_check(
    profile: &ProfileConfig,
    kind: ProviderId,
    is_default: bool,
    transport: TransportSpec,
    result: Result<AgentPreflight, PreflightError>,
    locale: Localizer,
) -> Check {
    let catalog = ProviderCatalog::effective(profile);
    let definition = catalog.get(&kind);
    let display_name = definition
        .map(|definition| definition.display_name.clone())
        .unwrap_or_else(|| kind.display_name());
    let name = format!("agent:{}", kind.binary_name());
    let origin = if transport.configured {
        "configured"
    } else {
        "default"
    };
    match result {
        Ok(preflight) => {
            let mut detail = format!(
                "{} ({}) -> {} [{}] · transport={} ({origin})",
                display_name,
                kind.binary_name(),
                preflight.binary.display(),
                preflight.version,
                transport.transport.as_str(),
            );
            if let Some(invalid) = &transport.invalid {
                detail.push_str(&format!(" · invalid configured transport `{invalid}`"));
                if let Some(hint) =
                    definition.and_then(|definition| definition.auth_hint.as_deref())
                {
                    detail.push_str(&format!(" · {hint}"));
                }
                return if is_default {
                    Check::fail(name, format!("default agent: {detail}"))
                } else {
                    Check::warn(name, detail)
                };
            }
            if transport.transport == AgentTransport::AcpStdio {
                match probe_acp(profile, kind, &preflight.binary, locale) {
                    Ok(report) => {
                        let agent_info = match (&report.agent_name, &report.agent_version) {
                            (Some(name), Some(version)) => format!(" · ACP agent={name} {version}"),
                            (Some(name), None) => format!(" · ACP agent={name}"),
                            _ => String::new(),
                        };
                        detail.push_str(&format!(
                            " · ACP supported{agent_info} · protocol={} · auth_methods={}",
                            report.protocol_version, report.auth_method_count
                        ));
                        detail.push_str(&format!(
                            " · capabilities(source=negotiated): {}",
                            capability_summary(&report.capabilities)
                        ));
                        return Check::ok(name, detail);
                    }
                    Err(message) => {
                        detail.push_str(&format!(" · ACP initialize failed: {message}"));
                        if let Some(hint) =
                            definition.and_then(|definition| definition.auth_hint.as_deref())
                        {
                            detail.push_str(&format!(" · {hint}"));
                        }
                        return if is_default {
                            Check::fail(name, format!("default agent: {detail}"))
                        } else {
                            Check::warn(name, detail)
                        };
                    }
                }
            }
            detail.push_str(" · native transport supported");
            let capabilities = catalog.static_capabilities(&kind, locale);
            detail.push_str(&format!(
                " · capabilities(source=static): {}",
                capability_summary(&capabilities)
            ));
            Check::ok(name, detail)
        }
        Err(err) => {
            let mut detail = format!(
                "{} ({}) transport={} ({origin}) {err}",
                display_name,
                kind.binary_name(),
                transport.transport.as_str(),
            );
            if let Some(invalid) = &transport.invalid {
                detail.push_str(&format!(" · invalid configured transport `{invalid}`"));
            }
            if let Some(hint) = definition.and_then(|definition| definition.auth_hint.as_deref()) {
                detail.push_str(&format!(" · {hint}"));
            }
            if is_default {
                Check::fail(name, format!("default agent: {detail}"))
            } else {
                Check::warn(name, detail)
            }
        }
    }
}

fn probe_acp(
    profile: &ProfileConfig,
    kind: ProviderId,
    binary: &std::path::Path,
    locale: Localizer,
) -> Result<larkline_agent::AcpProbeReport, String> {
    let spec = crate::context::acp_probe_spec(profile, kind, binary);
    let (_, timeout) = crate::context::probe_spec_for(Some(profile), kind);
    let cwd = larkline_contract::model::settings::profile_default_workspace(profile)
        .unwrap_or_else(|| {
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
        });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start async runtime: {error}"))?;
    runtime
        .block_on(larkline_agent::probe_acp_initialize(
            &spec, &cwd, timeout, locale,
        ))
        .map_err(|error| error.to_string())
}

fn capability_summary(capabilities: &larkline_core::AgentCapabilities) -> String {
    let flags = [
        ("streaming", capabilities.streaming),
        ("tool_updates", capabilities.tool_updates),
        ("permission_requests", capabilities.permission_requests),
        ("user_questions", capabilities.user_questions),
        ("image_input", capabilities.image_input),
        ("file_attachments", capabilities.file_attachments),
        ("session_resume", capabilities.session_resume),
        ("model_selection", capabilities.model_selection),
        ("effort_selection", capabilities.effort_selection),
        ("mode_selection", capabilities.mode_selection),
        ("plan_updates", capabilities.plan_updates),
        ("diff_updates", capabilities.diff_updates),
        ("usage", capabilities.usage),
        ("subagents", capabilities.subagents),
    ];
    let unsupported = flags
        .into_iter()
        .filter_map(|(name, supported)| (!supported).then_some(name))
        .collect::<Vec<_>>();
    let thinking = match capabilities.thinking {
        larkline_core::CapabilitySupport::Supported => "supported",
        larkline_core::CapabilitySupport::Unsupported => "unsupported",
        larkline_core::CapabilitySupport::Experimental => "experimental",
        larkline_core::CapabilitySupport::Unknown => "unknown",
    };
    if unsupported.is_empty() {
        format!("thinking={thinking}, all flags supported")
    } else {
        format!(
            "thinking={thinking}, unsupported: {}",
            unsupported.join(",")
        )
    }
}

/// Durable-runtime diagnostics for the profile's actual SQLite database.
/// A missing database is only a warning because file-backed state remains
/// supported until the first `larkline run`.
fn check_runtime_store(ctx: &AppContext) -> Check {
    let path = &ctx.paths.runtime_db_file;
    if !path.exists() {
        return Check::warn(
            "runtime store",
            format!(
                "{} not created yet; using file-backed state",
                path.display()
            ),
        );
    }
    let store = match SqliteStore::open(path) {
        Ok(store) => store,
        Err(error) => {
            return Check::fail(
                "runtime store",
                format!("{}: cannot open SQLite: {error}", path.display()),
            );
        }
    };
    let diagnostics = match store.diagnostics() {
        Ok(diagnostics) => diagnostics,
        Err(error) => {
            return Check::fail(
                "runtime store",
                format!(
                    "{}: cannot read SQLite diagnostics: {error}",
                    path.display()
                ),
            );
        }
    };
    let retention = ctx
        .profile()
        .map(larkline_core::durable::retention::EventRetentionPolicy::from_profile)
        .unwrap_or_default();
    let retention_label = if retention.is_enabled() {
        format!("{}d", retention.days)
    } else {
        "disabled".to_string()
    };
    let cleanup_policy = ctx
        .profile()
        .map(larkline_core::durable::retention::DurableCleanupPolicy::from_profile)
        .unwrap_or_default();
    let (session_cutoff, outbox_cutoff, inbound_cutoff, operations_cutoff) =
        cleanup_policy.cutoffs(chrono::Utc::now());
    let cleanup_label = if !cleanup_policy.is_enabled() {
        "disabled".to_string()
    } else {
        let policy = format!(
            "{}d/{}d/{}d/{}d max_batch={} startup={}",
            cleanup_policy.session_days,
            cleanup_policy.outbox_days,
            cleanup_policy.operations_days,
            cleanup_policy.inbound_days,
            cleanup_policy.max_batch,
            cleanup_policy.on_startup
        );
        match store.cleanup_preview(
            session_cutoff,
            outbox_cutoff,
            inbound_cutoff,
            operations_cutoff,
            false,
        ) {
            Ok(report) => format!(
                "policy={} sessions={} top_sessions={} outbox={} outbox_ops={} interaction_ops={} inbound={} messages={} skipped_sessions={}",
                policy,
                report.sessions,
                report.top_level_sessions,
                report.outbox,
                report.outbox_operations,
                report.interaction_operations,
                report.inbound_messages,
                report.messages,
                report.skipped_sessions
            ),
            Err(error) => format!("policy={} error({error})", policy),
        }
    };
    let age_label = |age: Option<i64>| {
        age.map(|seconds| format!("{seconds}s"))
            .unwrap_or_else(|| "-".to_string())
    };
    let unknown_ids = if diagnostics.unknown_turn_reasons.is_empty() {
        "-".to_string()
    } else {
        diagnostics.unknown_turn_reasons.join(",")
    };
    let dead_recent = if diagnostics.dead_letter_recent.is_empty() {
        "-".to_string()
    } else {
        diagnostics.dead_letter_recent.join(" | ")
    };
    let (verify_label, verify_ok) = match store.verify_integrity_sync() {
        Ok(report) => (
            format!(
                "ok={} quick_check={} orphans={} missing_indexes={}",
                report.is_ok(),
                report.quick_check,
                report.orphan_total(),
                report.missing_indexes.len()
            ),
            report.is_ok(),
        ),
        Err(error) => (format!("error({error})"), false),
    };
    let size_label = format!(
        "db={}B wal={}B pages={}x{} free={} mode={}",
        diagnostics.database_bytes,
        diagnostics.wal_bytes,
        diagnostics.page_count,
        diagnostics.page_size,
        diagnostics.freelist_count,
        diagnostics.journal_mode
    );
    let mut maintenance_label = if diagnostics.maintenance_tasks.is_empty() {
        match &diagnostics.maintenance_last_at {
            Some(at) => format!(
                "at={at} ok={} summary={}",
                diagnostics.maintenance_last_success.unwrap_or(false),
                diagnostics
                    .maintenance_last_summary
                    .as_deref()
                    .unwrap_or("-")
            ),
            None => "never".to_string(),
        }
    } else {
        diagnostics
            .maintenance_tasks
            .iter()
            .map(|task| {
                format!(
                    "{}:at={} ok={} ms={} summary={}",
                    task.task,
                    task.last_run_at.as_deref().unwrap_or("-"),
                    task.last_success.unwrap_or(false),
                    task.duration_ms
                        .map(|ms| ms.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                    task.last_summary.as_deref().unwrap_or("-")
                )
            })
            .collect::<Vec<_>>()
            .join(" | ")
    };
    if let Some(owner) = diagnostics.maintenance_lease_owner.as_deref() {
        maintenance_label.push_str(&format!(
            " lease={}@{}",
            owner,
            diagnostics
                .maintenance_lease_until
                .as_deref()
                .unwrap_or("-")
        ));
    }
    let wal_threshold = ctx
        .profile()
        .and_then(|profile| profile.preferences.as_ref())
        .and_then(|preferences| preferences.wal_warn_bytes)
        .unwrap_or(WAL_WARN_BYTES);
    let wal_warning = wal_warning_threshold_exceeded(diagnostics.wal_bytes, wal_threshold);
    if wal_warning {
        maintenance_label.push_str(&format!(" WAL>{wal_threshold}B"));
    }
    let vacuum_advice = vacuum_recommended(diagnostics.page_count, diagnostics.freelist_count);
    if vacuum_advice {
        maintenance_label.push_str(" vacuum_recommended");
    }
    let detail = format!(
        "SQLite: {} · schema {}/{} · verify={} · {size_label} · maintenance={maintenance_label} · outbox pending={} retry={} sending={} dead_letter={} oldest={} · interactions pending={} oldest={} · unknown turns={} ids={} · dead_letter_recent={} · event retention={} · cleanup={}",
        path.display(),
        diagnostics.schema_version,
        diagnostics.expected_schema_version,
        verify_label,
        diagnostics.outbox_pending,
        diagnostics.outbox_retry,
        diagnostics.outbox_sending,
        diagnostics.outbox_dead_letter,
        age_label(diagnostics.oldest_outbox_age_secs),
        diagnostics.interactions_pending,
        age_label(diagnostics.oldest_interaction_age_secs),
        diagnostics.turns_unknown,
        unknown_ids,
        dead_recent,
        retention_label,
        cleanup_label
    );
    if diagnostics.schema_version != diagnostics.expected_schema_version || !verify_ok {
        return Check::fail("runtime store", detail);
    }
    if wal_warning || vacuum_advice {
        return Check::warn("runtime store", detail);
    }
    Check::ok("runtime store", detail)
}

/// Registered bridge processes for this home root. Stale entries are left by
/// crashed or SIGKILLed runs and are worth surfacing as a warning.
fn check_process_registry(ctx: &AppContext) -> Check {
    let records = crate::ps::list_from(&ctx.paths.user_registry_file);
    let running = records.iter().filter(|record| record.alive).count();
    let stale = records.len().saturating_sub(running);
    let detail = format!(
        "{} bridge process(es) running, {} stale registry entry(ies)",
        running, stale
    );
    if stale > 0 {
        Check::warn("processes", detail)
    } else {
        Check::ok("processes", detail)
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
    use std::collections::BTreeMap;
    use std::path::Path;

    fn profile_with(default: ProviderId, enabled: Vec<ProviderId>) -> ProfileConfig {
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

    fn profile_with_binaries(
        default: ProviderId,
        enabled: Vec<ProviderId>,
        binaries: &[(ProviderId, &Path)],
    ) -> ProfileConfig {
        let mut profile = profile_with(default, enabled);
        profile.agents.as_mut().unwrap().binaries = Some(
            binaries
                .iter()
                .map(|(kind, path)| (*kind, path.to_string_lossy().into_owned()))
                .collect::<BTreeMap<_, _>>(),
        );
        profile
    }

    fn acp_script(version: &str) -> String {
        format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "{version}"
  exit 0
fi
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n -e 's/.*"id":\("[^"]*"\).*/\1/p' -e 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  case "$method" in
    initialize)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true,"promptCapabilities":{{"image":false,"embeddedContext":true}},"sessionCapabilities":{{"resume":{{}}}}}},"authMethods":[{{"id":"oauth","name":"OAuth"}}],"agentInfo":{{"name":"Fake ACP","version":"2.0.0"}}}}}}\n' "$id"
      ;;
  esac
done
"#
        )
    }

    #[test]
    fn doctor_checks_default_and_other_enabled_agents() {
        let dir = tempfile::tempdir().unwrap();
        let opencode = crate::context::write_executable_script(
            dir.path(),
            "opencode",
            &acp_script("opencode 1.2.3"),
        );
        let missing = dir.path().join("missing-claude");
        let profile = profile_with_binaries(
            ProviderId::new("opencode"),
            vec![ProviderId::new("opencode"), ProviderId::new("claude")],
            &[
                (ProviderId::new("opencode"), &opencode),
                (ProviderId::new("claude"), &missing),
            ],
        );
        let checks = collect_agent_checks(&profile);

        assert_eq!(checks.len(), 2, "{checks:?}");
        assert_eq!(checks[0].name, "agent:opencode");
        assert_eq!(checks[0].status, Status::Ok, "{}", checks[0].detail);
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
        assert!(
            checks[0].detail.contains("ACP supported"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0].detail.contains("agent=Fake ACP 2.0.0"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0].detail.contains("capabilities(source=negotiated)"),
            "{}",
            checks[0].detail
        );
        assert!(
            !checks[0].detail.contains("session_resume"),
            "negotiated loadSession should make session_resume supported: {}",
            checks[0].detail
        );

        assert_eq!(checks[1].name, "agent:claude");
        assert_eq!(checks[1].status, Status::Warn, "{}", checks[1].detail);
        assert!(
            checks[1].detail.contains("Claude Code"),
            "{}",
            checks[1].detail
        );
        assert!(
            checks[1].detail.contains("binary unavailable"),
            "{}",
            checks[1].detail
        );
    }

    #[test]
    fn doctor_fails_default_acp_provider_when_initialize_fails() {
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
        let profile = profile_with_binaries(
            ProviderId::new("opencode"),
            vec![ProviderId::new("opencode")],
            &[(ProviderId::new("opencode"), &no_acp)],
        );
        let checks = collect_agent_checks(&profile);
        assert_eq!(checks.len(), 1, "{checks:?}");
        assert_eq!(checks[0].name, "agent:opencode");
        assert_eq!(checks[0].status, Status::Fail, "{}", checks[0].detail);
        assert!(
            checks[0].detail.contains("default agent"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0].detail.contains("ACP initialize failed"),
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
            &acp_script("opencode 9.9.9"),
        );
        let profile = profile_with_binaries(
            ProviderId::new("opencode"),
            vec![ProviderId::new("opencode")],
            &[(ProviderId::new("opencode"), &opencode)],
        );
        let checks = collect_agent_checks(&profile);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, Status::Ok, "{:?}", checks[0]);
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
        let profile = profile_with_binaries(
            ProviderId::new("codex"),
            vec![ProviderId::new("codex"), ProviderId::new("opencode")],
            &[
                (ProviderId::new("codex"), &missing),
                (ProviderId::new("opencode"), &missing),
            ],
        );
        let checks = collect_agent_checks(&profile);
        assert_eq!(checks[0].name, "agent:codex");
        assert_eq!(checks[0].status, Status::Fail, "{}", checks[0].detail);
        assert_eq!(checks[1].name, "agent:opencode");
        assert_eq!(checks[1].status, Status::Warn, "{}", checks[1].detail);
    }

    #[test]
    fn doctor_checks_pi_native_rpc_transport_and_capabilities() {
        let dir = tempfile::tempdir().unwrap();
        let pi = crate::context::write_executable_script(
            dir.path(),
            "pi",
            r#"
if [ "$1" = "--version" ]; then echo "pi 0.4.0"; exit 0; fi
exit 2
"#,
        );
        let profile = profile_with_binaries(
            ProviderId::new("pi"),
            vec![ProviderId::new("pi")],
            &[(ProviderId::new("pi"), &pi)],
        );
        let checks = collect_agent_checks(&profile);
        assert_eq!(checks.len(), 1, "{checks:?}");
        assert_eq!(checks[0].status, Status::Ok, "{}", checks[0].detail);
        assert!(
            checks[0].detail.contains("Pi Coding Agent"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0].detail.contains("pi 0.4.0"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0]
                .detail
                .contains("transport=native_json_rpc (default)"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0].detail.contains("native transport supported"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0].detail.contains("capabilities(source=static)"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0].detail.contains("unsupported: subagents"),
            "{}",
            checks[0].detail
        );
    }

    #[test]
    fn doctor_flags_invalid_configured_transport_and_omp_defaults_to_acp() {
        let dir = tempfile::tempdir().unwrap();
        let omp =
            crate::context::write_executable_script(dir.path(), "omp", &acp_script("omp 1.0.0"));
        let profile = profile_with_binaries(
            ProviderId::new("omp"),
            vec![ProviderId::new("omp")],
            &[(ProviderId::new("omp"), &omp)],
        );
        let checks = collect_agent_checks(&profile);
        assert_eq!(checks[0].status, Status::Ok, "{}", checks[0].detail);
        assert!(
            checks[0].detail.contains("transport=acp_stdio (default)"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0].detail.contains("ACP supported"),
            "{}",
            checks[0].detail
        );

        let mut invalid = profile.clone();
        invalid.agents.as_mut().unwrap().providers = Some(BTreeMap::from([(
            ProviderId::new("omp"),
            larkline_kernel::config::ProviderConfig {
                transport: Some("bogus".to_string()),
                ..Default::default()
            },
        )]));
        let checks = collect_agent_checks(&invalid);
        assert_eq!(checks[0].status, Status::Fail, "{}", checks[0].detail);
        assert!(
            checks[0]
                .detail
                .contains("invalid configured transport `bogus`"),
            "{}",
            checks[0].detail
        );
    }

    #[test]
    fn doctor_warns_on_unknown_references_and_fails_unknown_default() {
        let profile: ProfileConfig = serde_json::from_value(serde_json::json!({
            "agentKind": "claude",
            "agents": {
                "enabled": ["claude", "ghost"],
                "default": "missing",
                "providers": {
                    "bad-custom": { "transport": "native_stdio" }
                }
            }
        }))
        .unwrap();
        let checks = provider_reference_checks(&profile);
        assert!(
            checks.iter().any(|check| check.status == Status::Warn
                && check.detail.contains("agents.enabled")
                && check.detail.contains("ghost")),
            "{checks:?}"
        );
        assert!(
            checks.iter().any(
                |check| check.status == Status::Fail && check.detail.contains("agents.default")
            ),
            "{checks:?}"
        );
        assert!(
            checks.iter().any(|check| check.status == Status::Warn
                && check.detail.contains("bad-custom")
                && check.detail.contains("acp_stdio")),
            "{checks:?}"
        );
    }

    #[test]
    fn doctor_validates_custom_acp_provider_with_handshake() {
        let dir = tempfile::tempdir().unwrap();
        let custom = crate::context::write_executable_script(
            dir.path(),
            "demo-acp",
            &acp_script("demo-acp 1.0.0"),
        );
        let profile: ProfileConfig = serde_json::from_value(serde_json::json!({
            "agents": {
                "enabled": ["demo-acp"],
                "providers": {
                    "demo-acp": {
                        "displayName": "Demo ACP",
                        "binary": custom.to_string_lossy(),
                        "args": ["--serve"],
                        "capabilityOverrides": { "thinking": "supported" }
                    }
                }
            }
        }))
        .unwrap();
        let checks = collect_agent_checks(&profile);
        assert_eq!(checks.len(), 1, "{checks:?}");
        assert_eq!(checks[0].name, "agent:demo-acp");
        assert_eq!(checks[0].status, Status::Ok, "{}", checks[0].detail);
        assert!(
            checks[0].detail.contains("Demo ACP"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0].detail.contains("ACP supported"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0].detail.contains("capabilities(source=negotiated)"),
            "{}",
            checks[0].detail
        );
    }

    #[test]
    fn doctor_reports_live_and_stale_process_registry_entries() {
        let dir = tempfile::tempdir().unwrap();
        let paths = larkline_persistence::AppPaths::resolve(dir.path(), "test").unwrap();
        std::fs::create_dir_all(paths.user_registry_file.parent().unwrap()).unwrap();
        let dead_pid = {
            let mut child = std::process::Command::new("sh")
                .args(["-c", "exit 0"])
                .spawn()
                .unwrap();
            let pid = child.id();
            let _ = child.wait();
            pid
        };
        let entry = |id: &str, pid: u32| {
            serde_json::json!({
                "id": id,
                "pid": pid,
                "appId": "cli_doctor",
                "tenant": "feishu",
                "profileName": "test",
                "agentKind": "claude",
                "configPath": "/tmp/config.json",
                "startedAt": "2026-01-01T00:00:00Z",
                "version": "0.1.0",
            })
        };
        std::fs::write(
            &paths.user_registry_file,
            serde_json::to_vec(&serde_json::json!({
                "entries": [
                    entry("live", std::process::id()),
                    entry("stale", dead_pid),
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let ctx = AppContext {
            root_dir: dir.path().to_path_buf(),
            config_file: paths.config_file.clone(),
            paths,
            root: larkline_core::RootConfig::default(),
        };
        let check = check_process_registry(&ctx);
        assert_eq!(check.status, Status::Warn);
        assert!(
            check.detail.contains("1 bridge process(es) running"),
            "{}",
            check.detail
        );
        assert!(check.detail.contains("1 stale"), "{}", check.detail);
    }
}

fn failure_count(checks: &[Check], strict: bool) -> usize {
    checks
        .iter()
        .filter(|c| c.status == Status::Fail || (strict && c.status == Status::Warn))
        .count()
}

#[cfg(test)]
mod strict {
    use super::*;

    #[test]
    fn wal_warning_threshold_is_boundary_inclusive() {
        assert!(!wal_warning_threshold_exceeded(
            WAL_WARN_BYTES - 1,
            WAL_WARN_BYTES
        ));
        assert!(wal_warning_threshold_exceeded(
            WAL_WARN_BYTES,
            WAL_WARN_BYTES
        ));
        assert!(wal_warning_threshold_exceeded(2048, 1024));
        assert!(!wal_warning_threshold_exceeded(1023, 1024));
    }

    #[test]
    fn vacuum_recommendation_triggers_at_quarter_free_pages() {
        assert!(!vacuum_recommended(0, 10));
        assert!(!vacuum_recommended(100, 24));
        assert!(vacuum_recommended(100, 25));
        assert!(vacuum_recommended(10, 5));
    }

    #[test]
    fn strict_counts_warnings_as_failures() {
        let checks = vec![
            Check::ok("one", "ok"),
            Check::warn("two", "warn"),
            Check::fail("three", "fail"),
        ];
        assert_eq!(failure_count(&checks, false), 1);
        assert_eq!(failure_count(&checks, true), 2);
    }
}
