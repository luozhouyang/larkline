//! End-to-end CLI tests with isolated homes and fake provider executables.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn write_fake_claude(dir: &Path, answer: &str) -> PathBuf {
    let path = dir.join("fake-claude");
    let body = format!(
        "#!/bin/sh\ncat >/dev/null 2>&1 || true\nprintf '%s\\n' '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"fake-native-1\"}}'\nprintf '%s\\n' '{{\"type\":\"assistant\",\"message\":{{\"id\":\"m1\",\"content\":[{{\"type\":\"text\",\"text\":\"{answer}\"}}]}}}}'\nprintf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}}'\n"
    );
    fs::write(&path, body).expect("write fake claude");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn write_home(home: &Path, binary: &Path) {
    fs::create_dir_all(home).unwrap();
    let config = serde_json::json!({
        "schemaVersion": 2,
        "activeProfile": "test",
        "profiles": {
            "test": {
                "schemaVersion": 2,
                "agentKind": "claude",
                "agents": {
                    "enabled": ["claude"],
                    "binaries": { "claude": binary.display().to_string() }
                }
            }
        }
    });
    fs::write(
        home.join("config.json"),
        serde_json::to_vec_pretty(&config).unwrap(),
    )
    .unwrap();
}

fn run_cli(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_larkline"))
        .env("LARKLINE_HOME", home)
        .env("LARKLINE_PROFILE", "test")
        .env_remove("LARKLINE_CALLBACK_SECRET")
        .args(args)
        .output()
        .expect("run larkline binary")
}

#[test]
fn task_command_runs_unified_driver_and_persists_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let binary = write_fake_claude(dir.path(), "hello from fake claude");
    write_home(&home, &binary);

    let output = run_cli(
        &home,
        &[
            "task",
            "--agent",
            "claude",
            "--cwd",
            workspace.to_str().unwrap(),
            "--prompt",
            "say hello",
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("status=Completed"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("hello from fake claude"),
        "stdout:\n{stdout}"
    );
}

#[test]
fn task_command_isolates_subagent_in_real_git_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "e2e@example.com"]);
    git(&["config", "user.name", "E2E"]);
    fs::write(repo.join("README.md"), "hello repo\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);

    let binary = write_fake_claude(dir.path(), "worktree answer");
    write_home(&home, &binary);
    let output = run_cli(
        &home,
        &[
            "task",
            "--agent",
            "claude",
            "--cwd",
            repo.to_str().unwrap(),
            "--worktree",
            "--prompt",
            "do work",
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("status=Completed"), "stdout:\n{stdout}");
    assert!(stdout.contains("worktree answer"), "stdout:\n{stdout}");
    let worktree = repo.join(".larkline/worktrees/task-1");
    assert!(
        worktree.join("README.md").exists(),
        "worktree={}",
        worktree.display()
    );
    assert!(
        stdout.contains(&worktree.display().to_string()),
        "stdout:\n{stdout}"
    );
}

#[test]
fn db_import_dry_run_reports_validation_without_network() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let binary = write_fake_claude(dir.path(), "unused");
    write_home(&home, &binary);
    let output = run_cli(&home, &["db", "import", "--dry-run"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("dry-run:"), "stdout:\n{stdout}");
}
