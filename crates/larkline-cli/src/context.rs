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

/// Resolve an agent binary, honouring `CLAUDE_BIN` / `CODEX_BIN` / `OPENCODE_BIN`.
pub fn resolve_agent_binary(
    kind: larkline_core::AgentKind,
) -> Result<PathBuf, larkline_agent::detect::DetectError> {
    let name = kind.binary_name();
    let configured =
        larkline_persistence::env::agent_bin_override(name).unwrap_or_else(|| name.to_string());
    larkline_agent::resolve_executable(&configured).map(|resolved| resolved.path)
}

/// Resolve an agent binary for a profile: `agents.binaries.<agent>` first,
/// then the environment override, then PATH. Matches the registry override
/// precedence used by `larkline run`.
pub fn resolve_agent_binary_for_profile(
    profile: Option<&larkline_core::ProfileConfig>,
    kind: larkline_core::AgentKind,
) -> Result<PathBuf, larkline_agent::detect::DetectError> {
    if let Some(configured) = profile
        .and_then(|profile| profile.agents.as_ref())
        .and_then(|agents| agents.binaries.as_ref())
        .and_then(|binaries| binaries.get(&kind))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        return larkline_agent::resolve_executable(configured).map(|resolved| resolved.path);
    }
    resolve_agent_binary(kind)
}

/// How long a single agent probe (`--version` / `acp --help`) may run.
pub const AGENT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Result of pre-flighting one agent binary. No login or network check is done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPreflight {
    pub kind: larkline_core::AgentKind,
    pub binary: PathBuf,
    pub version: String,
    /// Only probed for OpenCode: `Some(true)` when `acp --help` exits 0.
    pub acp_supported: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreflightError {
    Binary {
        kind: larkline_core::AgentKind,
        message: String,
    },
    Version {
        kind: larkline_core::AgentKind,
        binary: PathBuf,
        message: String,
    },
    Acp {
        kind: larkline_core::AgentKind,
        binary: PathBuf,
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
                message,
            } => write!(
                f,
                "{} ({}) at {}: `--version` failed: {message}",
                kind.display_name(),
                kind.binary_name(),
                binary.display()
            ),
            PreflightError::Acp {
                kind,
                binary,
                message,
            } => write!(
                f,
                "{} ({}) at {}: `acp --help` failed (OpenCode ACP unsupported): {message}",
                kind.display_name(),
                kind.binary_name(),
                binary.display()
            ),
        }
    }
}

impl std::error::Error for PreflightError {}

/// Resolve and probe `kind` using a profile's `agents.binaries` override.
pub fn preflight_agent_for_profile(
    profile: Option<&larkline_core::ProfileConfig>,
    kind: larkline_core::AgentKind,
) -> Result<AgentPreflight, PreflightError> {
    preflight_agent_for_profile_with_timeout(profile, kind, AGENT_PROBE_TIMEOUT)
}

/// Same as [`preflight_agent_for_profile`] with an explicit timeout for tests.
pub fn preflight_agent_for_profile_with_timeout(
    profile: Option<&larkline_core::ProfileConfig>,
    kind: larkline_core::AgentKind,
    timeout: Duration,
) -> Result<AgentPreflight, PreflightError> {
    let binary =
        resolve_agent_binary_for_profile(profile, kind).map_err(|err| PreflightError::Binary {
            kind,
            message: format!(
                "{err}; install {} or set {}_BIN / agents.binaries.{}",
                kind.display_name(),
                kind.binary_name().to_ascii_uppercase(),
                kind.binary_name()
            ),
        })?;
    preflight_binary(kind, &binary, timeout)
}

/// Check that `binary` exists and is executable, then run `--version`.
/// OpenCode additionally must accept `acp --help`. Login state is not checked.
pub fn preflight_binary(
    kind: larkline_core::AgentKind,
    binary: &Path,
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
        run_probe(binary, &["--version"], timeout).map_err(|message| PreflightError::Version {
            kind,
            binary: binary.to_path_buf(),
            message,
        })?;
    let version = first_nonempty_line(&version_output);
    let version = if version.is_empty() {
        "version unknown".to_string()
    } else {
        version
    };

    let acp_supported = if kind == larkline_core::AgentKind::Opencode {
        match run_probe(binary, &["acp", "--help"], timeout) {
            Ok(_) => Some(true),
            Err(message) => {
                return Err(PreflightError::Acp {
                    kind,
                    binary: binary.to_path_buf(),
                    message,
                });
            }
        }
    } else {
        None
    };

    Ok(AgentPreflight {
        kind,
        binary: binary.to_path_buf(),
        version,
        acp_supported,
    })
}

fn probe_command(binary: &Path, args: &[&str]) -> Result<Command, String> {
    #[cfg(windows)]
    {
        if larkline_agent::needs_cmd_shim(binary) {
            let owned: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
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
fn run_probe(binary: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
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
    use larkline_core::AgentKind;
    use std::time::Duration;

    const OPENCODE_SCRIPT: &str = r#"
if [ "$1" = "--version" ]; then
    echo "opencode 1.2.3"
    exit 0
fi
if [ "$1" = "acp" ] && [ "$2" = "--help" ]; then
    echo "usage: opencode acp"
    exit 0
fi
echo "unexpected args: $@" >&2
exit 2
"#;

    #[test]
    fn resolve_agent_binary_honours_opencode_bin() {
        let _guard = TEST_ENV_LOCK.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let script = write_executable_script(dir.path(), "fake-opencode", "exit 0");
        let previous = std::env::var_os("OPENCODE_BIN");
        unsafe {
            std::env::set_var("OPENCODE_BIN", &script);
        }
        let resolved = resolve_agent_binary(AgentKind::Opencode);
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
    fn preflight_opencode_checks_version_and_acp_help() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_executable_script(dir.path(), "opencode", OPENCODE_SCRIPT);
        let preflight =
            preflight_binary(AgentKind::Opencode, &script, Duration::from_secs(10)).unwrap();
        assert_eq!(preflight.kind, AgentKind::Opencode);
        assert_eq!(preflight.binary, script);
        assert_eq!(preflight.version, "opencode 1.2.3");
        assert_eq!(preflight.acp_supported, Some(true));
    }

    #[test]
    fn preflight_claude_does_not_probe_acp() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_executable_script(
            dir.path(),
            "claude",
            r#"
if [ "$1" = "acp" ]; then
    echo "acp must not be probed for claude" >&2
    exit 1
fi
echo "claude 9.9.9"
"#,
        );
        let preflight =
            preflight_binary(AgentKind::Claude, &script, Duration::from_secs(10)).unwrap();
        assert_eq!(preflight.version, "claude 9.9.9");
        assert_eq!(preflight.acp_supported, None);
    }

    #[test]
    fn preflight_fails_when_version_command_fails() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_executable_script(dir.path(), "broken", "echo boom >&2; exit 7");
        let err = preflight_binary(AgentKind::Opencode, &script, Duration::from_secs(10))
            .expect_err("failing --version must fail preflight");
        assert!(matches!(err, PreflightError::Version { .. }), "{err:?}");
        let text = err.to_string();
        assert!(text.contains("--version"), "{text}");
        assert!(text.contains("boom"), "{text}");
    }

    #[test]
    fn preflight_fails_when_opencode_lacks_acp_help() {
        let dir = tempfile::tempdir().unwrap();
        let script = write_executable_script(
            dir.path(),
            "opencode-no-acp",
            r#"
if [ "$1" = "--version" ]; then
    echo "opencode 1.2.3"
    exit 0
fi
echo "unknown command acp" >&2
exit 1
"#,
        );
        let err = preflight_binary(AgentKind::Opencode, &script, Duration::from_secs(10))
            .expect_err("missing ACP support must fail preflight");
        assert!(matches!(err, PreflightError::Acp { .. }), "{err:?}");
        let text = err.to_string();
        assert!(text.contains("acp --help"), "{text}");
        assert!(text.contains("unsupported"), "{text}");
    }

    #[test]
    fn preflight_rejects_missing_and_non_executable_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let err = preflight_binary(AgentKind::Codex, &missing, Duration::from_secs(1))
            .expect_err("missing binary must fail");
        assert!(matches!(err, PreflightError::Binary { .. }), "{err:?}");
        assert!(err.to_string().contains("does not exist"), "{err}");

        let plain = dir.path().join("plain");
        std::fs::write(&plain, "not executable").unwrap();
        let err = preflight_binary(AgentKind::Codex, &plain, Duration::from_secs(1))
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
        let result = preflight_binary(AgentKind::Codex, &script, Duration::from_secs(5));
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
        let err = preflight_binary(AgentKind::Codex, &script, Duration::from_secs(5))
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
        let err = preflight_binary(AgentKind::Codex, &script, Duration::from_millis(150))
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
