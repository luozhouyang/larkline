//! Child process supervision primitives shared by native and ACP runtimes.
//!
//! - [`child`]: shell-free argv spawning, process groups and tree cleanup.
//! - [`stdio`]: protocol stdout framing, bounded/redacted stderr capture.
//! - [`supervisor`]: lifecycle, timeouts, exit notification and shutdown.

pub mod child;
pub mod stdio;
pub mod supervisor;

pub use child::{
    AGENT_ENV_ALLOWLIST, AGENT_ENV_PREFIX_ALLOWLIST, FORBIDDEN_AGENT_ENV, ProcessExit, ProcessSpec,
    SpawnedChild, agent_env_vars, agent_env_vars_from_map, agent_env_vars_from_pairs,
    apply_agent_env, apply_agent_env_std, cleanup_process_group, cmd_shim_payload,
    configure_process_group, configure_std_process_group, escape_cmd_shim_arg,
    is_allowed_inherited_agent_env, is_forbidden_agent_env, kill_process_tree,
    kill_process_tree_sync, signal_process, signal_process_tree, spawn_child,
};
#[cfg(windows)]
pub use child::{cmd_shim_std_command, cmd_shim_tokio_command};
pub use stdio::{
    ProtocolLineReader, ProtocolStdout, Redactor, SharedStderrBuffer, StderrBuffer, StderrConfig,
    StderrSnapshot, drain_stderr, is_sensitive_key, redact_for_log, redact_json_for_log,
    redact_json_value, redact_sensitive, shared_stderr_buffer, spawn_stderr_drain,
    spawn_stderr_log_drain, truncate_stderr_line,
};
pub use supervisor::{
    ProcessExitHook, ProcessSupervisor, ProcessTimeouts, SupervisedProcess, SupervisorConfig,
    TimeoutPhase, timeout_error, with_phase_timeout,
};
