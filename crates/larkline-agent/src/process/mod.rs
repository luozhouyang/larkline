//! Child process supervision primitives shared by native and ACP runtimes.
//!
//! - [`child`]: shell-free argv spawning, process groups and tree cleanup.
//! - [`stdio`]: protocol stdout framing, bounded/redacted stderr capture.
//! - [`supervisor`]: lifecycle, timeouts, exit notification and shutdown.

pub mod child;
pub mod stdio;
pub mod supervisor;

pub use child::{
    ProcessExit, ProcessSpec, SpawnedChild, cleanup_process_group, configure_process_group,
    kill_process_tree, kill_process_tree_sync, signal_process, signal_process_tree, spawn_child,
};
pub use stdio::{
    ProtocolLineReader, ProtocolStdout, Redactor, SharedStderrBuffer, StderrBuffer, StderrConfig,
    StderrSnapshot, drain_stderr, is_sensitive_key, redact_sensitive, shared_stderr_buffer,
    spawn_stderr_drain, truncate_stderr_line,
};
pub use supervisor::{
    ProcessExitHook, ProcessSupervisor, ProcessTimeouts, SupervisedProcess, SupervisorConfig,
    TimeoutPhase, timeout_error, with_phase_timeout,
};
