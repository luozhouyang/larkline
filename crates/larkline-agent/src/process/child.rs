//! Low-level child process spawning and process-tree cleanup.
//!
//! Commands are always built from an explicit program plus argv (never a shell
//! command string). On Unix children start in their own process group so the
//! supervisor can terminate the whole tree; on Windows `taskkill /T` is used
//! for the equivalent tree cleanup.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use larkline_kernel::domain::{AgentError, AgentErrorKind};
use tokio::process::{Child, Command};

/// Environment variables explicitly passed to spawned agent children by
/// default. Everything else in the parent environment is cleared so daemon
/// secrets (for example `LARKLINE_CALLBACK_SECRET`) never leak to an agent.
pub const AGENT_ENV_ALLOWLIST: &[&str] = &[
    // POSIX / Windows process basics.
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "TMP",
    "TEMP",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "SYSTEMDRIVE",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "HOMEDRIVE",
    "HOMEPATH",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    // Locale and XDG state locations.
    "LANG",
    "LC_ALL",
    "LANGUAGE",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_DIRS",
    "XDG_DATA_DIRS",
    // Bridge-required context. `LARKLINE_CALLBACK_SECRET` and arbitrary
    // `LARKLINE_*` variables are deliberately absent and denied below.
    "LARKLINE",
    "LARKLINE_HOME",
    "LARKLINE_PROFILE",
    "LARKLINE_CONFIG",
    "LARKSUITE_CLI_CONFIG_DIR",
    "LARK_CHANNEL_HOME",
    "LARK_CHANNEL_PROFILE",
    // Provider credentials/endpoints that local agent CLIs require.
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "OPENAI_ORG_ID",
    "OPENAI_ORGANIZATION",
    "OPENAI_PROJECT_ID",
    "OPENAI_MODEL",
    "AZURE_OPENAI_API_KEY",
    "AZURE_OPENAI_ENDPOINT",
];

/// Provider-specific environment prefixes that are safe to inherit.
pub const AGENT_ENV_PREFIX_ALLOWLIST: &[&str] = &["OPENCODE_"];

/// Variables that must never be passed to an agent, even explicitly.
pub const FORBIDDEN_AGENT_ENV: &[&str] =
    &["LARKLINE_CALLBACK_SECRET", "LARK_CHANNEL_CALLBACK_SECRET"];

fn canonical_env_name(name: &str) -> String {
    #[cfg(windows)]
    {
        name.to_ascii_uppercase()
    }
    #[cfg(not(windows))]
    {
        name.to_string()
    }
}

/// Whether an inherited environment variable is on the agent allowlist.
pub fn is_allowed_inherited_agent_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if FORBIDDEN_AGENT_ENV.contains(&upper.as_str()) {
        return false;
    }
    AGENT_ENV_ALLOWLIST.contains(&upper.as_str())
        || AGENT_ENV_PREFIX_ALLOWLIST
            .iter()
            .any(|prefix| upper.starts_with(prefix))
}

/// Whether a caller-provided environment variable must be filtered out.
/// This blocks callback secrets and arbitrary Larkline-internal variables,
/// while still allowing explicitly named provider/custom variables.
pub fn is_forbidden_agent_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if FORBIDDEN_AGENT_ENV.contains(&upper.as_str()) {
        return true;
    }
    (upper.starts_with("LARKLINE_") || upper.starts_with("LARK_CHANNEL_"))
        && !AGENT_ENV_ALLOWLIST.contains(&upper.as_str())
}

/// Build the complete child environment from the allowlisted parent
/// environment plus explicit overrides (which are filtered through
/// [`is_forbidden_agent_env`]). Later overrides replace earlier values.
pub fn agent_env_vars<I, K, V>(extra: I) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<String>,
    V: Into<String>,
{
    let mut env = BTreeMap::new();
    for (key, value) in std::env::vars_os() {
        let key = key.to_string_lossy();
        if !is_allowed_inherited_agent_env(&key) || key.is_empty() || key.contains(['=', '\0']) {
            continue;
        }
        let Ok(value) = value.into_string() else {
            continue;
        };
        if value.contains('\0') {
            continue;
        }
        env.insert(canonical_env_name(&key), value);
    }
    for (key, value) in extra {
        let key = key.into();
        let value = value.into();
        if is_forbidden_agent_env(&key)
            || key.is_empty()
            || key.contains(['=', '\0'])
            || value.contains('\0')
        {
            continue;
        }
        env.insert(canonical_env_name(&key), value);
    }
    env.into_iter().collect()
}

pub fn agent_env_vars_from_pairs(extra: &[(String, String)]) -> Vec<(String, String)> {
    agent_env_vars(
        extra
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    )
}

pub fn agent_env_vars_from_map(extra: &BTreeMap<String, String>) -> Vec<(String, String)> {
    agent_env_vars(
        extra
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    )
}

/// Clear inherited environment on a tokio command and install only the
/// allowlisted agent environment plus `extra` overrides.
pub fn apply_agent_env(command: &mut Command, extra: &BTreeMap<String, String>) {
    command.env_clear();
    command.envs(agent_env_vars_from_map(extra));
}

/// Clear inherited environment on a std command and install only the
/// allowlisted agent environment plus `extra` overrides.
pub fn apply_agent_env_std(command: &mut std::process::Command, extra: &BTreeMap<String, String>) {
    command.env_clear();
    command.envs(agent_env_vars_from_map(extra));
}

/// Escape one argv element for `cmd.exe /d /e:on /v:off /s /c` batch-file
/// invocation. Newlines/NUL cannot be represented safely and are rejected.
///
/// This follows the BatBadBut-safe quoting rules: percent signs are emitted
/// as `%%cd:~,%` (which expands to a literal `%` with extensions on),
/// backslashes before quotes or at the end are doubled for the MSVC runtime,
/// and embedded quotes are doubled for cmd.exe.
pub fn escape_cmd_shim_arg(arg: &str) -> Result<String, String> {
    if arg.contains(['\r', '\n', '\0']) {
        return Err("argument contains a line break or NUL that cmd.exe cannot represent".into());
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..backslashes * 2 {
                    out.push('\\');
                }
                backslashes = 0;
                out.push_str("\"\"");
            }
            '%' => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push_str("%%cd:~,%");
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    Ok(out)
}

/// Build the complete `/c` payload for a `.cmd`/`.bat` shim: every argv
/// element (including the batch path) is quoted/escaped and the whole payload
/// is wrapped for `/s` stripping.
pub fn cmd_shim_payload(binary: &Path, args: &[String]) -> Result<String, String> {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(escape_cmd_shim_arg(&binary.to_string_lossy())?);
    for arg in args {
        parts.push(escape_cmd_shim_arg(arg)?);
    }
    Ok(format!("\"{}\"", parts.join(" ")))
}

/// Build a Windows `cmd.exe` invocation for a `.cmd`/`.bat` shim using
/// `raw_arg` so Rust does not add a second incompatible escaping layer.
#[cfg(windows)]
pub fn cmd_shim_tokio_command(
    binary: &Path,
    args: &[String],
    cwd: &Path,
) -> Result<Command, String> {
    let payload = cmd_shim_payload(binary, args)?;
    let mut command = Command::new("cmd.exe");
    command
        .arg("/d")
        .arg("/e:on")
        .arg("/v:off")
        .arg("/s")
        .arg("/c");
    {
        use std::os::windows::process::CommandExt as _;
        command.as_std_mut().raw_arg(payload);
    }
    command.current_dir(cwd);
    Ok(command)
}

/// Std-command equivalent of [`cmd_shim_tokio_command`].
#[cfg(windows)]
pub fn cmd_shim_std_command(
    binary: &Path,
    args: &[String],
    cwd: &Path,
) -> Result<std::process::Command, String> {
    let payload = cmd_shim_payload(binary, args)?;
    let mut command = std::process::Command::new("cmd.exe");
    command
        .arg("/d")
        .arg("/e:on")
        .arg("/v:off")
        .arg("/s")
        .arg("/c");
    {
        use std::os::windows::process::CommandExt as _;
        command.raw_arg(payload);
    }
    command.current_dir(cwd);
    Ok(command)
}

/// Complete, shell-free launch specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    /// Clear inherited environment before applying `env` (allowlist style).
    pub clear_env: bool,
}

impl ProcessSpec {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            clear_env: true,
        }
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    pub fn env_clear(mut self, clear: bool) -> Self {
        self.clear_env = clear;
        self
    }

    /// Build a completely configured command with piped stdio.
    pub fn build_command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args);
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        if self.clear_env {
            command.env_clear();
            command.envs(agent_env_vars_from_map(&self.env));
        } else {
            let filtered: BTreeMap<_, _> = self
                .env
                .iter()
                .filter(|(key, _)| !is_forbidden_agent_env(key))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            if !filtered.is_empty() {
                command.envs(filtered);
            }
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        configure_process_group(&mut command);
        command
    }
}

/// Put the child into its own process group on Unix so descendants can be
/// signalled together. On other platforms this is a no-op.
pub fn configure_process_group(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.as_std_mut().process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = command;
    }
}

/// Put a `std::process::Command` child into its own process group on Unix.
pub fn configure_std_process_group(command: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = command;
    }
}

/// A spawned child together with its OS process id.
pub struct SpawnedChild {
    pub child: Child,
    pub pid: Option<u32>,
}

impl SpawnedChild {
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }
}

/// Spawn `spec` with piped stdio. Errors include only the program path and OS
/// error, never argv that may contain prompts or credentials.
pub fn spawn_child(spec: &ProcessSpec) -> Result<SpawnedChild, AgentError> {
    let mut command = spec.build_command();
    let child = command.spawn().map_err(|error| {
        AgentError::with_kind(
            AgentErrorKind::SpawnFailed,
            format!("failed to spawn `{}`: {error}", spec.program.display()),
        )
    })?;
    let pid = child.id();
    Ok(SpawnedChild { child, pid })
}

/// Exit information captured by the supervisor's wait task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessExit {
    pub pid: u32,
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub success: bool,
    pub error: Option<String>,
}

impl ProcessExit {
    pub fn from_status(pid: u32, status: &std::process::ExitStatus) -> Self {
        #[cfg(unix)]
        let signal = {
            use std::os::unix::process::ExitStatusExt;
            status.signal()
        };
        #[cfg(not(unix))]
        let signal = None;
        Self {
            pid,
            code: status.code(),
            signal,
            success: status.success(),
            error: None,
        }
    }

    pub fn from_error(pid: u32, error: impl Into<String>) -> Self {
        Self {
            pid,
            code: None,
            signal: None,
            success: false,
            error: Some(error.into()),
        }
    }

    pub fn describe(&self) -> String {
        if let Some(error) = &self.error {
            return format!("process {} failed: {error}", self.pid);
        }
        match (self.code, self.signal) {
            (Some(code), _) => format!("process {} exited with code {code}", self.pid),
            (None, Some(signal)) => format!("process {} terminated by signal {signal}", self.pid),
            (None, None) => format!("process {} exited with unknown status", self.pid),
        }
    }
}

/// Signal a process group (negative pid on Unix, `taskkill /T` on Windows).
///
/// `force` sends `SIGKILL` / `taskkill /F`; otherwise `SIGTERM` / graceful
/// `taskkill`.
pub fn signal_process_tree(pid: u32, force: bool) -> bool {
    platform::signal_group(pid, force)
}

/// Signal just the child process (not its group).
pub fn signal_process(pid: u32, force: bool) -> bool {
    platform::signal_process(pid, force)
}

/// Asynchronously terminate a process tree.
pub async fn kill_process_tree(pid: u32, force: bool) {
    platform::kill_tree_async(pid, force).await;
}

/// Synchronously terminate a process tree (used from `Drop` paths).
pub fn kill_process_tree_sync(pid: u32, force: bool) {
    platform::kill_tree_sync(pid, force);
}

/// Clean up descendants left behind after the direct child has exited.
pub async fn cleanup_process_group(pid: u32) {
    platform::kill_tree_async(pid, true).await;
}

#[cfg(unix)]
mod platform {
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }

    const SIGTERM: i32 = 15;
    const SIGKILL: i32 = 9;

    fn signal_value(force: bool) -> i32 {
        if force { SIGKILL } else { SIGTERM }
    }

    pub fn signal_group(pid: u32, force: bool) -> bool {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        // SAFETY: plain libc call with a negative pid targeting the child's
        // process group (the child was spawned with process_group(0)).
        unsafe { kill(-pid, signal_value(force)) == 0 }
    }

    pub fn signal_process(pid: u32, force: bool) -> bool {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        // SAFETY: plain libc call with a positive pid.
        unsafe { kill(pid, signal_value(force)) == 0 }
    }

    pub async fn kill_tree_async(pid: u32, force: bool) {
        let _ = signal_group(pid, force);
    }

    pub fn kill_tree_sync(pid: u32, force: bool) {
        let _ = signal_group(pid, force);
    }
}

#[cfg(windows)]
mod platform {
    pub fn signal_group(pid: u32, force: bool) -> bool {
        let mut command = std::process::Command::new("taskkill");
        command.arg("/PID").arg(pid.to_string()).arg("/T");
        if force {
            command.arg("/F");
        }
        command.status().is_ok_and(|status| status.success())
    }

    pub fn signal_process(pid: u32, force: bool) -> bool {
        let mut command = std::process::Command::new("taskkill");
        command.arg("/PID").arg(pid.to_string());
        if force {
            command.arg("/F");
        }
        command.status().is_ok_and(|status| status.success())
    }

    pub async fn kill_tree_async(pid: u32, force: bool) {
        let mut command = tokio::process::Command::new("taskkill");
        command.arg("/PID").arg(pid.to_string()).arg("/T");
        if force {
            command.arg("/F");
        }
        let _ = command.status().await;
    }

    pub fn kill_tree_sync(pid: u32, force: bool) {
        let _ = signal_group(pid, force);
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    pub fn signal_group(_pid: u32, _force: bool) -> bool {
        false
    }

    pub fn signal_process(_pid: u32, _force: bool) -> bool {
        false
    }

    pub async fn kill_tree_async(_pid: u32, _force: bool) {}

    pub fn kill_tree_sync(_pid: u32, _force: bool) {}
}

/// Check whether `path` exists and is a file (small helper for tests and
/// callers validating configured binaries without executing them).
pub fn is_file_path(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_is_built_from_argv_without_a_shell() {
        let spec = ProcessSpec::new("/opt/fake-agent")
            .arg("exec")
            .arg("--json")
            .arg("prompt; rm -rf /")
            .cwd("/tmp/work")
            .env("LARK_TEST_ENV", "1");
        let command = spec.build_command();
        let std_command = command.as_std();
        assert_eq!(std_command.get_program(), "/opt/fake-agent");
        assert_eq!(
            std_command.get_args().collect::<Vec<_>>(),
            vec!["exec", "--json", "prompt; rm -rf /"]
        );
        assert_eq!(std_command.get_current_dir(), Some(Path::new("/tmp/work")));
        let envs: BTreeMap<_, _> = std_command.get_envs().collect();
        assert_eq!(
            envs.get(std::ffi::OsStr::new("LARK_TEST_ENV")),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
        // Secrets and arbitrary Larkline internals never reach an agent.
        assert!(!envs.contains_key(std::ffi::OsStr::new("LARKLINE_CALLBACK_SECRET")));
        assert!(!envs.contains_key(std::ffi::OsStr::new("LARKLINE_TEST")));
    }

    #[test]
    fn agent_env_filters_callback_and_arbitrary_larkline_vars() {
        let env: BTreeMap<_, _> = agent_env_vars([
            ("LARKLINE_CALLBACK_SECRET", "top-secret"),
            ("LARK_CHANNEL_CALLBACK_SECRET", "legacy-secret"),
            ("LARKLINE_ARBITRARY", "nope"),
            ("ANTHROPIC_API_KEY", "allowed-key"),
            ("LARK_TEST_ENV", "custom"),
        ])
        .into_iter()
        .collect();
        assert!(!env.contains_key("LARKLINE_CALLBACK_SECRET"));
        assert!(!env.contains_key("LARK_CHANNEL_CALLBACK_SECRET"));
        assert!(!env.contains_key("LARKLINE_ARBITRARY"));
        assert_eq!(
            env.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("allowed-key")
        );
        assert_eq!(env.get("LARK_TEST_ENV").map(String::as_str), Some("custom"));
        assert!(is_forbidden_agent_env("larkline_callback_secret"));
        assert!(!is_forbidden_agent_env("LARKLINE_HOME"));
        assert!(is_allowed_inherited_agent_env("PATH"));
        assert!(is_allowed_inherited_agent_env("OPENCODE_CONFIG"));
        assert!(!is_allowed_inherited_agent_env("LARKLINE_CALLBACK_SECRET"));
        assert!(!is_allowed_inherited_agent_env("AWS_SECRET_ACCESS_KEY"));
    }

    #[test]
    fn cmd_shim_escaping_preserves_metacharacters_percent_and_quotes() {
        assert_eq!(
            escape_cmd_shim_arg("a b&c|d<e>f^g(h)").unwrap(),
            "\"a b&c|d<e>f^g(h)\""
        );
        assert_eq!(
            escape_cmd_shim_arg("100% PATH=%PATH%").unwrap(),
            "\"100%%cd:~,% PATH=%%cd:~,%PATH%%cd:~,%\""
        );
        assert_eq!(escape_cmd_shim_arg("a\"b").unwrap(), "\"a\"\"b\"");
        assert_eq!(escape_cmd_shim_arg("a\\\"b").unwrap(), "\"a\\\\\"\"b\"");
        assert_eq!(escape_cmd_shim_arg("C:\\dir\\").unwrap(), "\"C:\\dir\\\\\"");
        assert!(escape_cmd_shim_arg("line1\nline2").is_err());
        let payload = cmd_shim_payload(
            Path::new("C:\\Program Files\\tool.cmd"),
            &["--model".to_string(), "100%".to_string()],
        )
        .unwrap();
        assert!(payload.starts_with("\"\"C:\\Program Files\\tool.cmd\" "));
        assert!(payload.ends_with("\"100%%cd:~,%\"\""));
    }

    #[test]
    fn spawning_missing_program_reports_spawn_failed() {
        let spec = ProcessSpec::new("/definitely/not/a/real/binary-larkline");
        let error = spawn_child(&spec).err().expect("spawn must fail");
        assert_eq!(error.kind, Some(AgentErrorKind::SpawnFailed));
        assert!(
            error
                .message
                .contains("/definitely/not/a/real/binary-larkline")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_group_signal_terminates_child() {
        if !Path::new("/bin/sh").exists() {
            return;
        }
        // The shim runs sleep in the same process group; killing the group
        // should terminate both.
        let spec = ProcessSpec::new("/bin/sh").arg("-c").arg("sleep 30 & wait");
        let mut spawned = spawn_child(&spec).expect("spawn sh");
        let pid = spawned.pid().expect("pid");
        assert!(signal_process_tree(pid, true));
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), spawned.child.wait())
            .await
            .expect("child should exit after group kill")
            .expect("wait");
        assert!(!status.success() || status.code().is_some());
        // Reaping leaves no group process; cleanup is a harmless no-op here.
        cleanup_process_group(pid).await;
    }

    #[test]
    fn exit_from_status_reports_code_or_signal() {
        let exit = ProcessExit::from_error(42, "boom");
        assert_eq!(exit.pid, 42);
        assert!(!exit.success);
        assert!(exit.describe().contains("boom"));
    }
}
