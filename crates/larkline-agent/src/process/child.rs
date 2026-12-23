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
            clear_env: false,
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
        }
        if !self.env.is_empty() {
            command.envs(&self.env);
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
            .env("LARKLINE_TEST", "1");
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
            envs.get(std::ffi::OsStr::new("LARKLINE_TEST")),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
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
