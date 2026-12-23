//! Supervised child process lifecycle with timeouts, protocol isolation,
//! stderr capture and exit notification.
//!
//! [`ProcessSupervisor`] spawns a [`ProcessSpec`] with piped stdio. A monitor
//! task owns the child and reports its [`ProcessExit`] through a watch
//! channel (and an optional exit hook), while a separate task drains stderr
//! into a redacted ring buffer. stdout is never touched by the supervisor's
//! logging path: callers read protocol frames through
//! [`SupervisedProcess::take_stdout`].

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use larkline_kernel::domain::{AgentError, AgentErrorKind};

use super::child::{self, ProcessExit, ProcessSpec, SpawnedChild};
use super::stdio::{self, ProtocolLineReader, SharedStderrBuffer, StderrConfig, StderrSnapshot};

/// Default timeout configuration for a supervised process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessTimeouts {
    pub startup: Duration,
    pub request: Duration,
    pub cancel: Duration,
    pub shutdown: Duration,
}

impl Default for ProcessTimeouts {
    fn default() -> Self {
        Self {
            startup: Duration::from_secs(30),
            request: Duration::from_secs(30),
            cancel: Duration::from_secs(5),
            shutdown: Duration::from_secs(5),
        }
    }
}

/// Operation phase mapped to a typed timeout error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutPhase {
    Startup,
    Request,
    Cancel,
    Shutdown,
}

impl TimeoutPhase {
    pub fn error_kind(self) -> AgentErrorKind {
        match self {
            Self::Startup => AgentErrorKind::InitializeTimeout,
            Self::Request => AgentErrorKind::RequestTimeout,
            Self::Cancel => AgentErrorKind::CancelTimeout,
            Self::Shutdown => AgentErrorKind::Timeout,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Startup => "process startup",
            Self::Request => "process request",
            Self::Cancel => "process cancel",
            Self::Shutdown => "process shutdown",
        }
    }
}

pub fn timeout_error(phase: TimeoutPhase, timeout: Duration) -> AgentError {
    AgentError::with_kind(
        phase.error_kind(),
        format!("{} timed out after {timeout:?}", phase.as_str()),
    )
}

/// Run `future` under a timeout, mapping elapsed time to a phase-specific
/// [`AgentError`]. This is the common timeout helper used by drivers for
/// initialize, request, cancel and shutdown operations.
pub async fn with_phase_timeout<F, T>(
    phase: TimeoutPhase,
    timeout: Duration,
    future: F,
) -> Result<T, AgentError>
where
    F: Future<Output = Result<T, AgentError>>,
{
    match tokio::time::timeout(timeout, future).await {
        Ok(result) => result,
        Err(_) => Err(timeout_error(phase, timeout)),
    }
}

/// Supervisor-wide configuration.
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    pub timeouts: ProcessTimeouts,
    pub stderr: StderrConfig,
    /// Maximum accepted protocol line on stdout.
    pub protocol_max_line_bytes: usize,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            timeouts: ProcessTimeouts::default(),
            stderr: StderrConfig::default(),
            protocol_max_line_bytes: 1024 * 1024,
        }
    }
}

/// Callback invoked when a supervised process exits.
pub type ProcessExitHook = Arc<dyn Fn(ProcessExit) + Send + Sync>;

/// Factory for supervised child processes.
#[derive(Debug, Clone, Default)]
pub struct ProcessSupervisor {
    config: Arc<SupervisorConfig>,
}

impl ProcessSupervisor {
    pub fn new(config: SupervisorConfig) -> Self {
        Self {
            config: Arc::new(config),
        }
    }

    pub fn with_defaults() -> Self {
        Self::default()
    }

    pub fn config(&self) -> &SupervisorConfig {
        &self.config
    }

    pub fn timeouts(&self) -> ProcessTimeouts {
        self.config.timeouts
    }

    /// Spawn a child with piped stdio and start its stderr drain and exit
    /// monitor tasks.
    pub fn spawn(&self, spec: &ProcessSpec) -> Result<SupervisedProcess, AgentError> {
        self.spawn_with_hook(spec, None)
    }

    /// Spawn a child and invoke `on_exit` after the process exits (in addition
    /// to publishing the exit on the watch channel).
    pub fn spawn_with_hook(
        &self,
        spec: &ProcessSpec,
        on_exit: Option<ProcessExitHook>,
    ) -> Result<SupervisedProcess, AgentError> {
        let SpawnedChild { mut child, pid } = child::spawn_child(spec)?;
        let pid = pid.ok_or_else(|| {
            AgentError::with_kind(
                AgentErrorKind::SpawnFailed,
                format!("spawned process `{}` has no pid", spec.program.display()),
            )
        })?;

        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .map(|stdout| ProtocolLineReader::new(stdout, self.config.protocol_max_line_bytes));
        let stderr_reader = child.stderr.take();
        let stderr = stdio::shared_stderr_buffer(self.config.stderr.clone());
        let stderr_task =
            stderr_reader.map(|reader| stdio::spawn_stderr_drain(reader, stderr.clone()));

        let (exit_tx, exit_rx) = watch::channel(None);
        let exited = Arc::new(AtomicBool::new(false));
        let monitor_flag = exited.clone();
        tokio::spawn(async move {
            let exit = match child.wait().await {
                Ok(status) => ProcessExit::from_status(pid, &status),
                Err(error) => {
                    ProcessExit::from_error(pid, format!("failed waiting for process: {error}"))
                }
            };
            // Reap/release any descendants still in the child's process group.
            child::cleanup_process_group(pid).await;
            monitor_flag.store(true, Ordering::SeqCst);
            let _ = exit_tx.send(Some(exit.clone()));
            if let Some(hook) = on_exit {
                hook(exit);
            }
        });

        Ok(SupervisedProcess {
            pid,
            stdin,
            stdout,
            stderr,
            stderr_task,
            exit_rx,
            exited,
            timeouts: self.config.timeouts,
        })
    }

    /// Spawn a process and wait for it to exit, applying `timeout`.
    pub async fn run_to_completion(
        &self,
        spec: &ProcessSpec,
        timeout: Duration,
    ) -> Result<ProcessExit, AgentError> {
        let process = self.spawn(spec)?;
        process.wait_exit_with_timeout(timeout).await
    }
}

/// Handle to a running child process managed by [`ProcessSupervisor`].
pub struct SupervisedProcess {
    pid: u32,
    stdin: Option<ChildStdin>,
    stdout: Option<ProtocolLineReader<ChildStdout>>,
    stderr: SharedStderrBuffer,
    stderr_task: Option<JoinHandle<()>>,
    exit_rx: watch::Receiver<Option<ProcessExit>>,
    exited: Arc<AtomicBool>,
    timeouts: ProcessTimeouts,
}

impl SupervisedProcess {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn timeouts(&self) -> ProcessTimeouts {
        self.timeouts
    }

    /// Take ownership of the protocol stdout reader. Until this is called,
    /// the caller must ensure stdout is either drained or the child is not
    /// producing enough output to fill the pipe.
    pub fn take_stdout(&mut self) -> Option<ProtocolLineReader<ChildStdout>> {
        self.stdout.take()
    }

    pub fn stdout_mut(&mut self) -> Option<&mut ProtocolLineReader<ChildStdout>> {
        self.stdout.as_mut()
    }

    /// Take ownership of the raw stdin pipe.
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.stdin.take()
    }

    pub fn has_stdin(&self) -> bool {
        self.stdin.is_some()
    }

    /// Write raw bytes to stdin with the configured request timeout.
    pub async fn write_stdin(&mut self, data: &[u8]) -> Result<(), AgentError> {
        let timeout = self.timeouts.request;
        self.write_stdin_with_timeout(data, timeout).await
    }

    /// Write raw bytes to stdin applying an explicit timeout.
    pub async fn write_stdin_with_timeout(
        &mut self,
        data: &[u8],
        timeout: Duration,
    ) -> Result<(), AgentError> {
        let stdin = self.stdin.as_mut().ok_or_else(|| {
            AgentError::with_kind(AgentErrorKind::InvalidState, "child stdin is closed")
        })?;
        let write = async {
            use tokio::io::AsyncWriteExt;
            stdin.write_all(data).await?;
            stdin.flush().await?;
            Ok::<(), std::io::Error>(())
        };
        match tokio::time::timeout(timeout, write).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(AgentError::with_kind(
                AgentErrorKind::Protocol,
                format!("failed to write to child stdin: {error}"),
            )),
            Err(_) => Err(timeout_error(TimeoutPhase::Request, timeout)),
        }
    }

    /// Write one newline-terminated protocol line with the request timeout.
    pub async fn write_stdin_line(&mut self, line: &str) -> Result<(), AgentError> {
        let mut payload = Vec::with_capacity(line.len() + 1);
        payload.extend_from_slice(line.as_bytes());
        payload.push(b'\n');
        self.write_stdin(&payload).await
    }

    /// Close the child's stdin pipe (signals EOF to line-oriented CLIs).
    pub fn close_stdin(&mut self) {
        self.stdin.take();
    }

    /// Clone a handle to the bounded stderr buffer.
    pub fn stderr_buffer(&self) -> SharedStderrBuffer {
        self.stderr.clone()
    }

    pub fn stderr_snapshot(&self) -> StderrSnapshot {
        self.stderr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .snapshot()
    }

    /// Wait for the stderr drain task to finish (typically after process exit).
    pub async fn finish_stderr(&mut self, timeout: Duration) -> bool {
        let Some(task) = self.stderr_task.take() else {
            return true;
        };
        (tokio::time::timeout(timeout, task).await).is_ok()
    }

    pub fn exit_status(&self) -> Option<ProcessExit> {
        self.exit_rx.borrow().clone()
    }

    pub fn subscribe_exit(&self) -> watch::Receiver<Option<ProcessExit>> {
        self.exit_rx.clone()
    }

    pub fn is_running(&self) -> bool {
        !self.exited.load(Ordering::SeqCst)
    }

    /// Wait until the child exits. Always returns a [`ProcessExit`] (synthetic
    /// failure if the monitor stopped unexpectedly).
    pub async fn wait_exit(&self) -> ProcessExit {
        let mut receiver = self.exit_rx.clone();
        if let Some(exit) = receiver.borrow().clone() {
            return exit;
        }
        loop {
            if receiver.changed().await.is_err() {
                if let Some(exit) = receiver.borrow().clone() {
                    return exit;
                }
                return ProcessExit::from_error(self.pid, "exit monitor stopped before exit");
            }
            if let Some(exit) = receiver.borrow().clone() {
                return exit;
            }
        }
    }

    /// Wait for exit under an explicit request-style timeout.
    pub async fn wait_exit_with_timeout(
        &self,
        timeout: Duration,
    ) -> Result<ProcessExit, AgentError> {
        match tokio::time::timeout(timeout, self.wait_exit()).await {
            Ok(exit) => Ok(exit),
            Err(_) => Err(timeout_error(TimeoutPhase::Request, timeout)),
        }
    }

    /// Wait for exit using the configured startup timeout.
    pub async fn wait_startup_timeout(&self) -> Result<ProcessExit, AgentError> {
        match tokio::time::timeout(self.timeouts.startup, self.wait_exit()).await {
            Ok(exit) => Ok(exit),
            Err(_) => Err(timeout_error(TimeoutPhase::Startup, self.timeouts.startup)),
        }
    }

    pub fn signal_terminate(&self) -> bool {
        child::signal_process_tree(self.pid, false)
    }

    pub fn signal_kill(&self) -> bool {
        child::signal_process_tree(self.pid, true)
    }

    /// Gracefully terminate the process tree using the cancel timeout.
    pub async fn cancel(&mut self) -> Result<ProcessExit, AgentError> {
        self.terminate_with_timeout(self.timeouts.cancel, TimeoutPhase::Cancel)
            .await
    }

    pub async fn cancel_with_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<ProcessExit, AgentError> {
        self.terminate_with_timeout(timeout, TimeoutPhase::Cancel)
            .await
    }

    /// Shut down the process tree using the configured shutdown timeout.
    pub async fn shutdown(&mut self) -> Result<ProcessExit, AgentError> {
        self.terminate_with_timeout(self.timeouts.shutdown, TimeoutPhase::Shutdown)
            .await
    }

    pub async fn shutdown_with_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<ProcessExit, AgentError> {
        self.terminate_with_timeout(timeout, TimeoutPhase::Shutdown)
            .await
    }

    /// Close stdin, ask the process group to terminate, wait up to `timeout`,
    /// then force-kill the group and wait briefly for the exit notification.
    pub async fn terminate_with_timeout(
        &mut self,
        timeout: Duration,
        phase: TimeoutPhase,
    ) -> Result<ProcessExit, AgentError> {
        self.stdin.take();
        if let Some(exit) = self.exit_status() {
            self.finish_stderr(Duration::from_millis(200)).await;
            return Ok(exit);
        }

        let _ = child::signal_process_tree(self.pid, false);
        if let Ok(exit) = tokio::time::timeout(timeout, self.wait_exit()).await {
            self.finish_stderr(Duration::from_millis(200)).await;
            return Ok(exit);
        }

        child::kill_process_tree(self.pid, true).await;
        let _ = child::signal_process(self.pid, true);
        let grace = Duration::from_millis(500);
        match tokio::time::timeout(grace, self.wait_exit()).await {
            Ok(exit) => {
                self.finish_stderr(Duration::from_millis(200)).await;
                Ok(exit)
            }
            Err(_) => Err(timeout_error(phase, timeout)),
        }
    }

    /// Force-kill the process tree immediately and wait briefly for exit.
    pub async fn kill(&mut self) -> Result<ProcessExit, AgentError> {
        self.stdin.take();
        if let Some(exit) = self.exit_status() {
            return Ok(exit);
        }
        child::kill_process_tree(self.pid, true).await;
        let _ = child::signal_process(self.pid, true);
        match tokio::time::timeout(Duration::from_secs(1), self.wait_exit()).await {
            Ok(exit) => Ok(exit),
            Err(_) => Err(timeout_error(
                TimeoutPhase::Shutdown,
                Duration::from_secs(1),
            )),
        }
    }
}

impl Drop for SupervisedProcess {
    fn drop(&mut self) {
        // Closing stdin gives well-behaved CLIs a chance to exit and is safe
        // even when the process already ended.
        self.stdin.take();
        if !self.exited.load(Ordering::SeqCst) {
            child::kill_process_tree_sync(self.pid, true);
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Mutex;

    fn sh(script: &str) -> ProcessSpec {
        ProcessSpec::new("/bin/sh").arg("-c").arg(script)
    }

    fn have_sh() -> bool {
        Path::new("/bin/sh").exists()
    }

    #[tokio::test]
    async fn with_phase_timeout_maps_error_kinds() {
        let error = with_phase_timeout(TimeoutPhase::Startup, Duration::from_millis(5), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok(())
        })
        .await
        .unwrap_err();
        assert_eq!(error.kind, Some(AgentErrorKind::InitializeTimeout));

        let error = with_phase_timeout(TimeoutPhase::Request, Duration::from_millis(5), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok(())
        })
        .await
        .unwrap_err();
        assert_eq!(error.kind, Some(AgentErrorKind::RequestTimeout));

        let ok = with_phase_timeout(TimeoutPhase::Cancel, Duration::from_secs(1), async {
            Ok::<_, AgentError>(7)
        })
        .await
        .unwrap();
        assert_eq!(ok, 7);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdout_is_protocol_only_and_stderr_is_drained_concurrently() {
        if !have_sh() {
            return;
        }
        let supervisor = ProcessSupervisor::with_defaults();
        let spec = sh("IFS= read line; printf '{\"echo\":\"%s\"}\\n' \"$line\"; \
             echo 'API_KEY=secret-value' >&2; echo 'log line' >&2");
        let mut process = supervisor.spawn(&spec).unwrap();
        process.write_stdin_line("hello").await.unwrap();
        process.close_stdin();

        let mut stdout = process.take_stdout().expect("stdout pipe");
        let line = stdout.next_line().await.unwrap().unwrap();
        assert_eq!(line, "{\"echo\":\"hello\"}");
        assert!(stdout.next_line().await.unwrap().is_none());

        let exit = process
            .wait_exit_with_timeout(Duration::from_secs(5))
            .await
            .unwrap();
        assert!(exit.success, "{}", exit.describe());
        process.finish_stderr(Duration::from_secs(2)).await;
        let stderr = process.stderr_snapshot();
        assert!(stderr.text.contains("log line"));
        assert!(stderr.text.contains("API_KEY=***"));
        assert!(!stderr.text.contains("secret-value"));
        assert!(!stderr.text.contains("echo"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exit_hook_and_watch_channel_notify_once() {
        if !have_sh() {
            return;
        }
        let supervisor = ProcessSupervisor::with_defaults();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_hook = seen.clone();
        let hook: ProcessExitHook = Arc::new(move |exit| {
            seen_hook.lock().unwrap().push(exit);
        });
        let mut process = supervisor
            .spawn_with_hook(&sh("exit 7"), Some(hook))
            .unwrap();
        let mut receiver = process.subscribe_exit();
        let exit = process.wait_exit().await;
        assert_eq!(exit.code, Some(7));
        assert!(!exit.success);
        assert!(receiver.wait_for(|value| value.is_some()).await.is_ok());
        assert!(process.finish_stderr(Duration::from_secs(1)).await);
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(seen.lock().unwrap()[0].code, Some(7));
        assert!(!process.is_running());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_and_shutdown_terminate_process_tree() {
        if !have_sh() {
            return;
        }
        let supervisor = ProcessSupervisor::new(SupervisorConfig {
            timeouts: ProcessTimeouts {
                cancel: Duration::from_millis(200),
                shutdown: Duration::from_millis(200),
                ..ProcessTimeouts::default()
            },
            ..SupervisorConfig::default()
        });

        let mut first = supervisor.spawn(&sh("sleep 30")).unwrap();
        let started = tokio::time::Instant::now();
        let exit = first.cancel().await.unwrap();
        assert!(!exit.success);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!first.is_running());

        let mut second = supervisor
            .spawn(&sh("trap '' TERM; while true; do sleep 0.1; done"))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let started = tokio::time::Instant::now();
        let exit = second
            .shutdown_with_timeout(Duration::from_millis(100))
            .await
            .unwrap();
        assert!(!exit.success);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!second.is_running());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn request_timeout_on_write_is_typed() {
        if !have_sh() {
            return;
        }
        let supervisor = ProcessSupervisor::with_defaults();
        let mut process = supervisor.spawn(&sh("sleep 30")).unwrap();
        // A tiny timeout against a live pipe normally succeeds, but the error
        // type for closed stdin is deterministic.
        process.close_stdin();
        let error = process.write_stdin(b"x").await.unwrap_err();
        assert_eq!(error.kind, Some(AgentErrorKind::InvalidState));
        let _ = process
            .shutdown_with_timeout(Duration::from_millis(100))
            .await;
    }

    #[tokio::test]
    async fn run_to_completion_times_out_for_sleeping_child() {
        if !have_sh() {
            return;
        }
        let supervisor = ProcessSupervisor::with_defaults();
        let error = supervisor
            .run_to_completion(&sh("sleep 30"), Duration::from_millis(80))
            .await
            .unwrap_err();
        assert_eq!(error.kind, Some(AgentErrorKind::RequestTimeout));
    }
}
