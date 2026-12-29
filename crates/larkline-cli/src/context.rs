//! Shared command context: paths, root config and keystore helpers.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use larkline_core::RootConfig;
use larkline_i18n::DisplayLocale;
use larkline_persistence::CoreError;
use larkline_persistence::keystore::Keystore;
use larkline_persistence::paths::AppPaths;
use larkline_persistence::store::{active_profile_name, load_or_default};

use crate::cli::Cli;

pub struct AppContext {
    pub root_dir: PathBuf,
    pub config_file: PathBuf,
    pub paths: AppPaths,
    pub root: RootConfig,
}

impl AppContext {
    pub fn load(cli: &Cli) -> anyhow::Result<Self> {
        let root_dir = cli
            .home
            .clone()
            .unwrap_or_else(larkline_persistence::paths::default_root_dir);
        let config_file = root_dir.join("config.json");
        let root = load_or_default(&config_file)?;

        let profile = cli
            .profile
            .clone()
            .or_else(larkline_persistence::env::profile_override)
            .unwrap_or_else(|| active_profile_name(&root));

        let paths = AppPaths::resolve(root_dir.clone(), &profile)?;
        Ok(Self {
            root_dir,
            config_file,
            paths,
            root,
        })
    }

    pub fn profile_name(&self) -> &str {
        &self.paths.profile
    }

    pub fn profile(&self) -> Option<&larkline_core::ProfileConfig> {
        self.root.profile(&self.paths.profile)
    }

    pub fn require_profile(&self) -> anyhow::Result<&larkline_core::ProfileConfig> {
        self.profile()
            .ok_or_else(|| CoreError::UnknownProfile(self.paths.profile.clone()).into())
    }

    pub fn keystore(&self) -> Keystore {
        Keystore::new(&self.paths.secrets_file, &self.paths.keystore_salt_file)
    }

    /// Effective CLI display language: `--lang` wins over the profile default.
    pub fn display_locale(&self, cli: &Cli) -> anyhow::Result<DisplayLocale> {
        if let Some(raw) = cli.lang.as_deref() {
            return DisplayLocale::parse(raw).ok_or_else(|| {
                anyhow::anyhow!("unsupported display language `{raw}`; use zh or en")
            });
        }
        Ok(self
            .profile()
            .map(|profile| profile.display_locale())
            .unwrap_or_default())
    }

    /// Resolve the profile's App Secret to plaintext.
    pub fn app_secret(&self) -> anyhow::Result<String> {
        let profile = self.require_profile()?;
        let keystore = self.keystore();
        Ok(larkline_persistence::store::resolve_app_secret(
            &self.root, profile, &keystore,
        )?)
    }
}

/// Keystore for an arbitrary profile under the same root.
pub fn keystore_for(root_dir: &Path, profile: &str) -> anyhow::Result<Keystore> {
    let paths = AppPaths::resolve(root_dir.to_path_buf(), profile)?;
    Ok(Keystore::new(
        &paths.secrets_file,
        &paths.keystore_salt_file,
    ))
}

/// Parse a built-in provider id/alias for CLI arguments.
pub fn resolve_builtin_provider(raw: &str) -> anyhow::Result<larkline_core::ProviderId> {
    let available = larkline_core::provider_catalog::builtin_ids()
        .iter()
        .map(|id| id.as_str().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    match larkline_core::ProviderId::parse_canonical(raw) {
        Some(id)
            if larkline_core::provider_catalog::ProviderCatalog::builtin().contains_key(&id) =>
        {
            Ok(id)
        }
        _ => anyhow::bail!("unknown agent `{raw}`; available: {available}"),
    }
}

/// Parse a provider id/alias accepted by the active profile (built-in or
/// custom ACP provider).
pub fn resolve_profile_provider(
    profile: &larkline_core::ProfileConfig,
    raw: &str,
) -> anyhow::Result<larkline_core::ProviderId> {
    let catalog = larkline_core::provider_catalog::ProviderCatalog::effective(profile);
    let available = profile
        .enabled_agents()
        .iter()
        .map(|id| id.as_str().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    match larkline_core::ProviderId::parse_canonical(raw) {
        Some(id) if catalog.get(&id).is_some() => Ok(id),
        _ => anyhow::bail!(
            "unknown agent `{raw}`; available: {}",
            if available.is_empty() {
                "-"
            } else {
                &available
            }
        ),
    }
}

/// Resolve an agent binary using the unified precedence:
/// `agents.binaries.<id>` -> `agents.providers.<id>.binary` -> `<ID>_BIN`
/// -> catalog default -> provider id.
pub fn resolve_agent_binary(
    kind: larkline_core::ProviderId,
) -> Result<PathBuf, larkline_agent::detect::DetectError> {
    resolve_agent_binary_for_profile(None, kind)
}

/// Resolve an agent binary for a profile using the unified precedence.
pub fn resolve_agent_binary_for_profile(
    profile: Option<&larkline_core::ProfileConfig>,
    kind: larkline_core::ProviderId,
) -> Result<PathBuf, larkline_agent::detect::DetectError> {
    let fallback_profile;
    let profile_ref = match profile {
        Some(profile) => profile,
        None => {
            fallback_profile = larkline_core::ProfileConfig::default();
            &fallback_profile
        }
    };
    let catalog = larkline_core::provider_catalog::ProviderCatalog::effective(profile_ref);
    let definition = catalog.get(&kind);
    let command = larkline_agent::binary_command_for(profile_ref, kind, definition, &|name| {
        std::env::var(name).ok()
    });
    larkline_agent::resolve_executable(&command).map(|resolved| resolved.path)
}

/// Default timeout for a single agent version probe.
pub const AGENT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Result of pre-flighting one agent binary (version probe only; ACP is
/// verified separately with a real `initialize` handshake).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPreflight {
    pub kind: larkline_core::ProviderId,
    pub binary: PathBuf,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreflightError {
    Binary {
        kind: larkline_core::ProviderId,
        message: String,
    },
    Version {
        kind: larkline_core::ProviderId,
        binary: PathBuf,
        args: Vec<String>,
        message: String,
    },
}

impl fmt::Display for PreflightError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PreflightError::Binary { kind, message } => write!(
                f,
                "{} ({}) binary unavailable: {message}",
                kind.display_name(),
                kind.binary_name()
            ),
            PreflightError::Version {
                kind,
                binary,
                args,
                message,
            } => write!(
                f,
                "{} ({}) at {}: `{}` failed: {message}",
                kind.display_name(),
                kind.binary_name(),
                binary.display(),
                args.join(" ")
            ),
        }
    }
}

impl std::error::Error for PreflightError {}

/// Effective probe arguments and timeout for `kind` under `profile`.
pub fn probe_spec_for(
    profile: Option<&larkline_core::ProfileConfig>,
    kind: larkline_core::ProviderId,
) -> (Vec<String>, Duration) {
    let fallback_profile;
    let profile_ref = match profile {
        Some(profile) => profile,
        None => {
            fallback_profile = larkline_core::ProfileConfig::default();
            &fallback_profile
        }
    };
    let catalog = larkline_core::provider_catalog::ProviderCatalog::effective(profile_ref);
    match catalog.get(&kind) {
        Some(definition) => (
            definition.probe.version_args.clone(),
            Duration::from_millis(definition.probe.timeout_ms.max(100)),
        ),
        None => (vec!["--version".to_string()], AGENT_PROBE_TIMEOUT),
    }
}

/// Resolve and probe `kind` using a profile's catalog/config probe settings.
pub fn preflight_agent_for_profile(
    profile: Option<&larkline_core::ProfileConfig>,
    kind: larkline_core::ProviderId,
) -> Result<AgentPreflight, PreflightError> {
    let (args, timeout) = probe_spec_for(profile, kind);
    preflight_agent_for_profile_with_probe(profile, kind, &args, timeout)
}

/// Same as [`preflight_agent_for_profile`] with an explicit timeout for tests.
pub fn preflight_agent_for_profile_with_timeout(
    profile: Option<&larkline_core::ProfileConfig>,
    kind: larkline_core::ProviderId,
    timeout: Duration,
) -> Result<AgentPreflight, PreflightError> {
    let (args, _) = probe_spec_for(profile, kind);
    preflight_agent_for_profile_with_probe(profile, kind, &args, timeout)
}

fn preflight_agent_for_profile_with_probe(
    profile: Option<&larkline_core::ProfileConfig>,
    kind: larkline_core::ProviderId,
    args: &[String],
    timeout: Duration,
) -> Result<AgentPreflight, PreflightError> {
    let binary =
        resolve_agent_binary_for_profile(profile, kind).map_err(|err| PreflightError::Binary {
            kind,
            message: format!(
                "{err}; install {} or set {} / agents.binaries.{}",
                kind.display_name(),
                kind.env_bin_var(),
                kind
            ),
        })?;
    preflight_binary_with_args(kind, &binary, args, timeout)
}

/// Check that `binary` exists and is executable, then run the catalog probe
/// arguments (default `--version`).
pub fn preflight_binary(
    kind: larkline_core::ProviderId,
    binary: &Path,
    timeout: Duration,
) -> Result<AgentPreflight, PreflightError> {
    let (args, _) = probe_spec_for(None, kind);
    preflight_binary_with_args(kind, binary, &args, timeout)
}

fn preflight_binary_with_args(
    kind: larkline_core::ProviderId,
    binary: &Path,
    args: &[String],
    timeout: Duration,
) -> Result<AgentPreflight, PreflightError> {
    match std::fs::metadata(binary) {
        Err(err) => {
            return Err(PreflightError::Binary {
                kind,
                message: format!("{} does not exist: {err}", binary.display()),
            });
        }
        Ok(meta) if !meta.is_file() => {
            return Err(PreflightError::Binary {
                kind,
                message: format!("{} is not a file", binary.display()),
            });
        }
        Ok(_) => {}
    }
    if !is_executable(binary) {
        return Err(PreflightError::Binary {
            kind,
            message: format!("{} is not executable", binary.display()),
        });
    }

    let version_output =
        run_probe(binary, args, timeout).map_err(|message| PreflightError::Version {
            kind,
            binary: binary.to_path_buf(),
            args: args.to_vec(),
            message,
        })?;
    let version = first_nonempty_line(&version_output);
    let version = if version.is_empty() {
        "version unknown".to_string()
    } else {
        version
    };

    Ok(AgentPreflight {
        kind,
        binary: binary.to_path_buf(),
        version,
    })
}

/// Build the ACP launch spec used by `doctor` to perform a real handshake.
pub fn acp_probe_spec(
    profile: &larkline_core::ProfileConfig,
    kind: larkline_core::ProviderId,
    binary: &Path,
) -> larkline_agent::acp::runtime::AcpLaunchSpec {
    let catalog = larkline_core::provider_catalog::ProviderCatalog::effective(profile);
    let definition = catalog.get(&kind).cloned();
    let args = profile
        .agents
        .as_ref()
        .and_then(|agents| agents.providers.as_ref())
        .and_then(|providers| providers.get(&kind))
        .and_then(|config| config.args.clone())
        .or_else(|| definition.as_ref().map(|def| def.default_args.clone()))
        .unwrap_or_default();
    match definition {
        Some(definition) => larkline_agent::acp::runtime::AcpLaunchSpec::from_definition(
            &definition,
            binary.to_path_buf(),
            args,
        ),
        None => {
            larkline_agent::acp::runtime::AcpLaunchSpec::new(kind, binary.to_path_buf()).args(args)
        }
    }
}

fn probe_command(binary: &Path, args: &[String]) -> Result<Command, String> {
    #[cfg(windows)]
    {
        if larkline_agent::needs_cmd_shim(binary) {
            let owned: Vec<String> = args.to_vec();
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let mut command = larkline_agent::process::cmd_shim_std_command(binary, &owned, &cwd)?;
            larkline_agent::process::apply_agent_env_std(
                &mut command,
                &std::collections::BTreeMap::new(),
            );
            larkline_agent::process::configure_std_process_group(&mut command);
            return Ok(command);
        }
    }
    let mut command = Command::new(binary);
    command.args(args);
    larkline_agent::process::apply_agent_env_std(&mut command, &std::collections::BTreeMap::new());
    larkline_agent::process::configure_std_process_group(&mut command);
    Ok(command)
}

/// Run a short-lived probe process. Returns combined output on exit status 0;
/// kills and reaps the child (and its process tree) when it exceeds `timeout`.
fn run_probe(binary: &Path, args: &[String], timeout: Duration) -> Result<String, String> {
    let mut command = probe_command(binary, args)?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut attempts = 0u8;
    let mut child = loop {
        match command.spawn() {
            Ok(child) => break child,
            Err(err) if err.raw_os_error() == Some(26) && attempts < 10 => {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => return Err(format!("cannot spawn: {err}")),
        }
    };
    let pid = child.id();
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // Reap any descendants left behind before collecting pipes.
                larkline_agent::process::kill_process_tree_sync(pid, true);
                let output = child
                    .wait_with_output()
                    .map_err(|err| format!("cannot collect output: {err}"))?;
                let combined = combined_output(&output.stdout, &output.stderr);
                if status.success() {
                    return Ok(combined);
                }
                return Err(if combined.is_empty() {
                    format!("exited with {status}")
                } else {
                    format!("exited with {status}: {combined}")
                });
            }
            Ok(None) => {
                if started.elapsed() >= timeout {
                    larkline_agent::process::kill_process_tree_sync(pid, true);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("timed out after {}ms", timeout.as_millis()));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                larkline_agent::process::kill_process_tree_sync(pid, true);
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("failed waiting for process: {err}"));
            }
        }
    }
}

fn combined_output(stdout: &[u8], stderr: &[u8]) -> String {
    let out = String::from_utf8_lossy(stdout).trim().to_string();
    let err = String::from_utf8_lossy(stderr).trim().to_string();
    let combined = match (out.is_empty(), err.is_empty()) {
        (true, true) => String::new(),
        (false, true) => out,
        (true, false) => err,
        (false, false) => format!("{out} {err}"),
    };
    larkline_agent::process::redact_for_log(&combined, 2048)
}

fn first_nonempty_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string()
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file(),
        Err(_) => false,
    }
}

/// Prompt for a value without echoing it (used for App Secrets).
pub fn prompt_secret(prompt: impl AsRef<str>) -> anyhow::Result<String> {
    let value = rpassword::prompt_password(prompt.as_ref())?;
    if value.trim().is_empty() {
        anyhow::bail!("empty secret");
    }
    Ok(value)
}

#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(all(test, unix))]
pub(crate) fn write_executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake script");
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&path, permissions).unwrap();
    path
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use larkline_core::ProviderId;
    use std::time::Duration;

    const OPENCODE_SCRIPT: &str = r#"
if [ "$1" = "--version" ]; then
    echo "opencode 1.2.3"
    exit 0
fi
echo "unexpected args: $@" >&2
exit 2
"#;

    #[test]
    fn resolve_agent_binary_honours_env_override() {
        let _guard = TEST_ENV_LOCK.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let script = write_executable_script(dir.path(), "fake-opencode", "exit 0");
        let previous = std::env::var_os("OPENCODE_BIN");
        unsafe {
            std::env::set_var("OPENCODE_BIN", &script);
        }
        let resolved = resolve_agent_binary(ProviderId::new("opencode"));
        unsafe {
            match previous {
                Some(value) => std::env::set_var("OPENCODE_BIN", value),
                None => std::env::remove_var("OPENCODE_BIN"),
            }
        }
        let resolved = resolved.expect("OPENCODE_BIN should resolve");
        assert_eq!(resolved, script);
    }

    #[test]
    fn resolve_agent_binary_prefers_profile_overrides_over_env() {
        let _guard = TEST_ENV_LOCK.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let env_script = write_executable_script(dir.path(), "env-pi", "exit 0");
        let provider_script = write_executable_script(dir.path(), "provider-pi", "exit 0");
        let binaries_script = write_executable_script(dir.path(), "binaries-pi", "exit 0");
        let previous = std::env::var_os("PI_BIN");
        unsafe {
            std::env::set_var("PI_BIN", &env_script);
        }
        let mut profile = larkline_core::ProfileConfig::default();
        let providers = profile
            .agents
            .get_or_insert_with(Default::default)
            .providers
            .get_or_insert_with(Default::default);
        providers.insert(
            ProviderId::new("pi"),
            larkline_core::ProviderConfig {
                binary: Some(provider_script.to_string_lossy().into_owned()),
                ..Default::default()
            },
        );
        let provider_resolved =
            resolve_agent_binary_for_profile(Some(&profile), ProviderId::new("pi"));
        profile
            .agents
            .as_mut()
            .unwrap()
            .binaries
            .get_or_insert_with(Default::default)
            .insert(
                ProviderId::new("pi"),
                binaries_script.to_string_lossy().into_owned(),
            );
        let binaries_resolved =
            resolve_agent_binary_for_profile(Some(&profile), ProviderId::new("pi"));
        unsafe {
            match previous {
                Some(value) => std::env::set_var("PI_BIN", value),
                None => std::env::remove_var("PI_BIN"),
            }
        }
        assert_eq!(provider_resolved.unwrap(), provider_script);
        assert_eq!(binaries_resolved.unwrap(), binaries_script);
    }

    #[test]
    fn preflight_probes_version_from_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_executable_script(dir.path(), "opencode", OPENCODE_SCRIPT);
        let preflight = preflight_binary(
            ProviderId::new("opencode"),
            &script,
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(preflight.kind, ProviderId::new("opencode"));
        assert_eq!(preflight.binary, script);
        assert_eq!(preflight.version, "opencode 1.2.3");
    }

    #[test]
    fn preflight_uses_profile_probe_version_args() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_executable_script(
            dir.path(),
            "qwen",
            r#"
if [ "$1" = "-V" ]; then
    echo "qwen 0.9.0"
    exit 0
fi
echo "unexpected args: $@" >&2
exit 2
"#,
        );
        let mut profile = larkline_core::ProfileConfig::default();
        profile
            .agents
            .get_or_insert_with(Default::default)
            .providers
            .get_or_insert_with(Default::default)
            .insert(
                ProviderId::new("qwen"),
                larkline_core::ProviderConfig {
                    binary: Some(script.to_string_lossy().into_owned()),
                    probe: Some(larkline_core::ProbeConfig {
                        version_args: Some(vec!["-V".to_string()]),
                        timeout_ms: None,
                    }),
                    ..Default::default()
                },
            );
        let preflight = preflight_agent_for_profile(Some(&profile), ProviderId::new("qwen"))
            .expect("qwen -V probe");
        assert_eq!(preflight.version, "qwen 0.9.0");
    }

    #[test]
    fn preflight_fails_when_version_command_fails() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_executable_script(dir.path(), "broken", "echo boom >&2; exit 7");
        let err = preflight_binary(
            ProviderId::new("opencode"),
            &script,
            Duration::from_secs(10),
        )
        .expect_err("failing --version must fail preflight");
        assert!(matches!(err, PreflightError::Version { .. }), "{err:?}");
        let text = err.to_string();
        assert!(text.contains("--version"), "{text}");
        assert!(text.contains("boom"), "{text}");
    }

    #[test]
    fn preflight_rejects_missing_and_non_executable_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let err = preflight_binary(ProviderId::new("codex"), &missing, Duration::from_secs(1))
            .expect_err("missing binary must fail");
        assert!(matches!(err, PreflightError::Binary { .. }), "{err:?}");
        assert!(err.to_string().contains("does not exist"), "{err}");

        let plain = dir.path().join("plain");
        std::fs::write(&plain, "not executable").unwrap();
        let err = preflight_binary(ProviderId::new("codex"), &plain, Duration::from_secs(1))
            .expect_err("non-executable file must fail");
        assert!(matches!(err, PreflightError::Binary { .. }), "{err:?}");
        assert!(err.to_string().contains("not executable"), "{err}");
    }

    #[test]
    fn combined_probe_output_is_redacted_and_bounded() {
        let long = format!(
            "api_key=sk-live-123 Authorization: Bearer tok.secret {}",
            "x".repeat(4096)
        );
        let output = combined_output(long.as_bytes(), b"password=hunter2");
        assert!(!output.contains("sk-live-123"));
        assert!(!output.contains("tok.secret"));
        assert!(!output.contains("hunter2"));
        assert!(output.chars().count() <= 2049, "{}", output.chars().count());
    }

    #[test]
    fn preflight_probe_clears_inherited_secrets() {
        let _guard = TEST_ENV_LOCK.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let script = write_executable_script(
            dir.path(),
            "env-probe",
            r#"
if [ -n "$LARKLINE_CALLBACK_SECRET" ]; then
    echo "leaked=$LARKLINE_CALLBACK_SECRET" >&2
    exit 9
fi
echo "probe 1.0"
"#,
        );
        let previous = std::env::var_os("LARKLINE_CALLBACK_SECRET");
        // SAFETY: serialized through TEST_ENV_LOCK.
        unsafe {
            std::env::set_var("LARKLINE_CALLBACK_SECRET", "top-secret");
        }
        let result = preflight_binary(ProviderId::new("codex"), &script, Duration::from_secs(5));
        // SAFETY: serialized through TEST_ENV_LOCK.
        unsafe {
            match previous {
                Some(value) => std::env::set_var("LARKLINE_CALLBACK_SECRET", value),
                None => std::env::remove_var("LARKLINE_CALLBACK_SECRET"),
            }
        }
        let preflight = result.expect("probe must not see inherited callback secret");
        assert_eq!(preflight.version, "probe 1.0");
    }

    #[test]
    fn preflight_redacts_probe_stderr_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_executable_script(
            dir.path(),
            "leaky",
            "echo 'api_key=sk-live-secret' >&2; exit 7",
        );
        let err = preflight_binary(ProviderId::new("codex"), &script, Duration::from_secs(5))
            .expect_err("failing version probe must error");
        let text = err.to_string();
        assert!(!text.contains("sk-live-secret"), "{text}");
        assert!(text.contains("api_key=***"), "{text}");
    }

    #[test]
    fn preflight_times_out_and_kills_hanging_probe() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_executable_script(dir.path(), "hanging", "exec sleep 5");
        let started = Instant::now();
        let err = preflight_binary(
            ProviderId::new("codex"),
            &script,
            Duration::from_millis(150),
        )
        .expect_err("hanging probe must time out");
        assert!(matches!(err, PreflightError::Version { .. }), "{err:?}");
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "timeout should stop the probe promptly, took {:?}",
            started.elapsed()
        );
    }
}
