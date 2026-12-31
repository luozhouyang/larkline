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

fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).expect("write fake provider script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn write_home_with_binaries(home: &Path, binaries: &[(&str, &Path)]) {
    fs::create_dir_all(home).unwrap();
    let enabled: Vec<&str> = binaries.iter().map(|(kind, _)| *kind).collect();
    let mut binary_map = serde_json::Map::new();
    for (kind, path) in binaries {
        binary_map.insert(
            (*kind).to_string(),
            serde_json::Value::String(path.display().to_string()),
        );
    }
    let config = serde_json::json!({
        "schemaVersion": 2,
        "activeProfile": "test",
        "profiles": {
            "test": {
                "schemaVersion": 2,
                "agentKind": "claude",
                "agents": {
                    "enabled": enabled,
                    "binaries": binary_map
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

fn write_home(home: &Path, binary: &Path) {
    write_home_with_binaries(home, &[("claude", binary)]);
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
    let worktrees_root = repo.join(".larkline/worktrees");
    let entries: Vec<_> = fs::read_dir(&worktrees_root)
        .expect("read worktrees dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("task-1"))
        })
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "expected one task-1 worktree in {entries:?}"
    );
    let worktree = &entries[0];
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

fn write_fake_codex(dir: &Path, answer: &str) -> PathBuf {
    let body = r#"#!/bin/sh
cat >/dev/null 2>&1 || true
printf '%s\n' '{"type":"thread.started","thread_id":"codex-cli-1"}'
printf '%s\n' '{"type":"item.completed","item":{"id":"msg-1","type":"agent_message","text":"__ANSWER__"}}'
printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":2}}'
"#
    .replace("__ANSWER__", answer);
    write_script(dir, "fake-codex", &body)
}

fn write_fake_pi_rpc_provider(dir: &Path, name: &str, answer: &str) -> PathBuf {
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  type=$(printf '%s' "$line" | sed -n 's/.*"type":"\([^"]*\)".*/\1/p')
  case "$type" in
    get_state)
      printf '{"id":"%s","type":"response","command":"get_state","success":true,"data":{"sessionId":"pi-session-1","model":{"provider":"mock"}}}\n' "$id"
      ;;
    prompt)
      printf '{"id":"%s","type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}\n' "$id"
      printf '%s\n' '{"type":"agent_start"}'
      printf '%s\n' '{"type":"message_start","message":{"role":"assistant","content":[]}}'
      printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"__ANSWER__"}}'
      printf '%s\n' '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"__ANSWER__"}]}}'
      printf '%s\n' '{"type":"agent_settled","aborted":false}'
      ;;
  esac
done
"#
    .replace("__ANSWER__", answer);
    write_script(dir, name, &body)
}

fn write_fake_acp_provider(dir: &Path, name: &str, answer: &str) -> PathBuf {
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n -e 's/.*"id":\("[^"]*"\).*/\1/p' -e 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
  case "$method" in
    initialize)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":false,"promptCapabilities":{"image":true,"embeddedContext":true},"sessionCapabilities":{"resume":{}}},"authMethods":[],"agentInfo":{"name":"Fake ACP","version":"0.1.0"}}}\n' "$id"
      ;;
    session/new)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"native-session-1"}}\n' "$id"
      ;;
    session/prompt)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"native-session-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"__ANSWER__"}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#
    .replace("__ANSWER__", answer);
    write_script(dir, name, &body)
}

#[test]
fn task_command_supports_all_five_provider_protocols() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let claude = write_fake_claude(dir.path(), "answer-claude");
    let codex = write_fake_codex(dir.path(), "answer-codex");
    let opencode = write_fake_acp_provider(dir.path(), "fake-opencode", "answer-opencode");
    let pi = write_fake_pi_rpc_provider(dir.path(), "fake-pi", "answer-pi");
    let omp = write_fake_acp_provider(dir.path(), "fake-omp", "answer-omp");
    write_home_with_binaries(
        &home,
        &[
            ("claude", &claude),
            ("codex", &codex),
            ("opencode", &opencode),
            ("pi", &pi),
            ("omp", &omp),
        ],
    );
    for (agent, answer) in [
        ("claude", "answer-claude"),
        ("codex", "answer-codex"),
        ("opencode", "answer-opencode"),
        ("pi", "answer-pi"),
        ("omp", "answer-omp"),
    ] {
        let output = run_cli(
            &home,
            &[
                "task",
                "--agent",
                agent,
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
            "{agent} failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(stdout.contains("status=Completed"), "{agent}: {stdout}");
        assert!(
            stdout.contains(&format!("provider={agent}")),
            "{agent}: {stdout}"
        );
        assert!(stdout.contains(answer), "{agent}: {stdout}");
    }
}

#[test]
fn task_command_reports_provider_failure_with_nonzero_exit() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let crash = write_script(
        dir.path(),
        "fake-codex-crash",
        "#!/bin/sh\ncat >/dev/null 2>&1 || true\nprintf '%s\\n' '{\"type\":\"thread.started\",\"thread_id\":\"crash\"}'\nexit 7\n",
    );
    write_home_with_binaries(&home, &[("codex", &crash)]);
    let output = run_cli(
        &home,
        &[
            "task",
            "--agent",
            "codex",
            "--cwd",
            workspace.to_str().unwrap(),
            "--prompt",
            "hello",
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("status=Failed"), "stdout:\n{stdout}");
    assert!(
        stderr.contains("one or more subagent tasks did not complete"),
        "stderr:\n{stderr}"
    );
}

#[tokio::test]
async fn db_outbox_commands_list_retry_and_purge_dead_letters() {
    use chrono::Utc;
    use larkline_contract::model::durable::{OutboxEntry, OutboxStatus};
    use larkline_contract::ports::durable::OutboxRepository;
    use larkline_persistence::AppPaths;
    use larkline_persistence::sqlite::SqliteStore;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let binary = write_fake_claude(dir.path(), "unused");
    write_home(&home, &binary);
    let paths = AppPaths::resolve(&home, "test").expect("app paths");
    let store = SqliteStore::open(&paths.runtime_db_file).expect("open runtime db");
    let dead = OutboxEntry {
        id: "outbox-dead-1".into(),
        profile_id: "test".into(),
        conversation_id: None,
        aggregate_id: "turn-dead".into(),
        aggregate_version: 1,
        destination: "feishu:chat".into(),
        payload: serde_json::json!({"kind":"text","text":"x"}),
        status: OutboxStatus::DeadLetter,
        attempts: 3,
        next_attempt_at: None,
        last_error: Some("permanent payload failure".into()),
        created_at: Utc::now(),
        sent_at: None,
    };
    OutboxRepository::enqueue(&store, &dead).await.unwrap();

    let list = run_cli(&home, &["db", "outbox", "list"]);
    let stdout = String::from_utf8_lossy(&list.stdout);
    assert!(list.status.success(), "stdout:\n{stdout}");
    assert!(stdout.contains("outbox-dead-1"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("permanent payload failure"),
        "stdout:\n{stdout}"
    );
    let show = run_cli(&home, &["db", "outbox", "show", "outbox-dead-1"]);
    let stdout = String::from_utf8_lossy(&show.stdout);
    assert!(show.status.success(), "stdout:\n{stdout}");
    assert!(stdout.contains("payload:"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("permanent payload failure"),
        "stdout:\n{stdout}"
    );

    let retry = run_cli(&home, &["db", "outbox", "retry", "outbox-dead-1"]);
    let stdout = String::from_utf8_lossy(&retry.stdout);
    assert!(retry.status.success(), "stdout:\n{stdout}");
    assert!(stdout.contains("requeued"), "stdout:\n{stdout}");
    let listed_after = OutboxRepository::dead_letters(&store, 10).await.unwrap();
    assert!(listed_after.is_empty());
    let audit = run_cli(&home, &["db", "outbox", "audit", "outbox-dead-1"]);
    let stdout = String::from_utf8_lossy(&audit.stdout);
    assert!(audit.status.success(), "stdout:\n{stdout}");
    assert!(stdout.contains("action=retry"), "stdout:\n{stdout}");
    assert!(stdout.contains("operator=cli"), "stdout:\n{stdout}");

    let another = OutboxEntry {
        id: "outbox-dead-2".into(),
        aggregate_id: "turn-dead-2".into(),
        ..dead
    };
    OutboxRepository::enqueue(&store, &another).await.unwrap();
    let purge = run_cli(&home, &["db", "outbox", "purge", "outbox-dead-2"]);
    let stdout = String::from_utf8_lossy(&purge.stdout);
    assert!(purge.status.success(), "stdout:\n{stdout}");
    assert!(stdout.contains("purged 1"), "stdout:\n{stdout}");
    assert_eq!(
        OutboxRepository::dead_letter_count(&store).await.unwrap(),
        0
    );
    let verify = run_cli(&home, &["db", "verify"]);
    let stdout = String::from_utf8_lossy(&verify.stdout);
    let stderr = String::from_utf8_lossy(&verify.stderr);
    assert!(
        verify.status.success(),
        "purged audit rows must not fail verify; stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("detached_outbox_operations=1"),
        "stdout:\n{stdout}"
    );
    let repaired = run_cli(&home, &["db", "repair"]);
    assert!(repaired.status.success());
    let verify_after = run_cli(&home, &["db", "verify"]);
    let stdout = String::from_utf8_lossy(&verify_after.stdout);
    assert!(verify_after.status.success(), "stdout:\n{stdout}");
    assert!(
        stdout.contains("detached_outbox_operations=1"),
        "stdout:\n{stdout}"
    );
}

#[test]
fn db_cleanup_command_reports_dry_run_and_cleanup_counts() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let config = serde_json::json!({
        "schemaVersion": 2,
        "activeProfile": "test",
        "profiles": {
            "test": {
                "schemaVersion": 2,
                "agentKind": "claude",
                "preferences": {
                    "sessionRetentionDays": 1,
                    "outboxAuditRetentionDays": 1
                }
            }
        }
    });
    fs::write(
        home.join("config.json"),
        serde_json::to_vec_pretty(&config).unwrap(),
    )
    .unwrap();

    let preview = run_cli(&home, &["db", "cleanup", "--dry-run"]);
    let stdout = String::from_utf8_lossy(&preview.stdout);
    let stderr = String::from_utf8_lossy(&preview.stderr);
    assert!(
        preview.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains(
            "dry-run: sessions=0 top_level_sessions=0 turns=0 events=0 messages=0 interactions=0 inbound=0 outbox=0 outbox_operations=0 interaction_operations=0 turn_origins=0 turn_reconciliations=0 turn_final_replies=0 audit_deleted=false skipped_sessions=0 orphan_rows_removed=0"
        ),
        "stdout:\n{stdout}"
    );

    let cleanup = run_cli(&home, &["db", "cleanup", "--delete-audit"]);
    let stdout = String::from_utf8_lossy(&cleanup.stdout);
    let stderr = String::from_utf8_lossy(&cleanup.stderr);
    assert!(
        cleanup.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains(
            "cleaned: sessions=0 top_level_sessions=0 turns=0 events=0 messages=0 interactions=0 inbound=0 outbox=0 outbox_operations=0 interaction_operations=0 turn_origins=0 turn_reconciliations=0 turn_final_replies=0 audit_deleted=true skipped_sessions=0 orphan_rows_removed=0"
        ),
        "stdout:\n{stdout}"
    );
}

#[test]
fn db_turns_command_lists_unknown_turn_and_resolves_conditionally() {
    use larkline_contract::ports::durable::TurnRepository;
    use larkline_kernel::domain::{AgentSessionRecordId, SessionId, Turn, TurnId, TurnStatus};
    use larkline_persistence::paths::AppPaths;
    use larkline_persistence::sqlite::SqliteStore;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let config = serde_json::json!({
        "schemaVersion": 2,
        "activeProfile": "test",
        "profiles": {
            "test": {
                "schemaVersion": 2,
                "agentKind": "claude"
            }
        }
    });
    fs::write(
        home.join("config.json"),
        serde_json::to_vec_pretty(&config).unwrap(),
    )
    .unwrap();
    let paths = AppPaths::resolve(home.clone(), "test").unwrap();
    let store = SqliteStore::open(&paths.runtime_db_file).unwrap();
    let turn = Turn {
        id: TurnId::new("turn-cli-unknown"),
        session_id: SessionId::new("session-cli"),
        agent_session_id: AgentSessionRecordId::new("agent-cli"),
        sequence: 1,
        status: TurnStatus::Unknown,
        idempotency_key: "key-cli-unknown".into(),
        started_at: None,
        completed_at: None,
        error: None,
    };
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(TurnRepository::insert(&store, &turn))
        .unwrap();
    drop(store);

    let list = run_cli(&home, &["db", "turns", "list"]);
    let stdout = String::from_utf8_lossy(&list.stdout);
    assert!(list.status.success(), "stdout:\n{stdout}");
    assert!(stdout.contains("turn-cli-unknown"), "stdout:\n{stdout}");
    assert!(stdout.contains("status=Unknown"), "stdout:\n{stdout}");

    let show = run_cli(&home, &["db", "turns", "show", "turn-cli-unknown"]);
    let stdout = String::from_utf8_lossy(&show.stdout);
    assert!(show.status.success(), "stdout:\n{stdout}");
    assert!(
        stdout.contains("idempotency_key=key-cli-unknown"),
        "stdout:\n{stdout}"
    );

    let resolved = run_cli(
        &home,
        &[
            "db",
            "turns",
            "resolve",
            "turn-cli-unknown",
            "--outcome",
            "failed",
            "--operator",
            "test-operator",
            "--reason",
            "manual reconciliation",
        ],
    );
    let stdout = String::from_utf8_lossy(&resolved.stdout);
    assert!(resolved.status.success(), "stdout:\n{stdout}");
    assert!(
        stdout.contains("resolved unknown turn") && stdout.contains("audit recorded"),
        "stdout:\n{stdout}"
    );
    let audit = run_cli(&home, &["db", "turns", "audit", "turn-cli-unknown"]);
    let stdout = String::from_utf8_lossy(&audit.stdout);
    assert!(audit.status.success(), "stdout:\n{stdout}");
    assert!(
        stdout.contains("operator=test-operator"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("reason=manual reconciliation"),
        "stdout:\n{stdout}"
    );

    let again = run_cli(
        &home,
        &[
            "db",
            "turns",
            "resolve",
            "turn-cli-unknown",
            "--outcome",
            "abandoned",
            "--reason",
            "second resolution attempt",
        ],
    );
    assert!(!again.status.success(), "second resolution must fail");

    let empty = run_cli(&home, &["db", "turns", "list"]);
    let stdout = String::from_utf8_lossy(&empty.stdout);
    assert!(empty.status.success());
    assert!(stdout.contains("none"), "stdout:\n{stdout}");
}

#[tokio::test]
async fn db_interactions_commands_list_show_and_cancel_waiting_turn() {
    use larkline_contract::ports::durable::{
        DurableTransactionPort, InteractionRepository, TurnRepository,
    };
    use larkline_kernel::domain::{
        AgentSessionRecordId, InteractionId, InteractionPayload, InteractionStatus,
        PendingInteraction, ProviderId, QuestionRequest, SessionId, Turn, TurnId, TurnStatus,
    };
    use larkline_persistence::AppPaths;
    use larkline_persistence::sqlite::SqliteStore;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let config = serde_json::json!({
        "schemaVersion": 2,
        "activeProfile": "test",
        "profiles": {"test": {"schemaVersion": 2, "agentKind": "claude"}}
    });
    fs::write(
        home.join("config.json"),
        serde_json::to_vec_pretty(&config).unwrap(),
    )
    .unwrap();
    let paths = AppPaths::resolve(home.clone(), "test").unwrap();
    let store = SqliteStore::open(&paths.runtime_db_file).unwrap();
    let now = chrono::Utc::now();
    let turn = Turn {
        id: TurnId::new("turn-interaction"),
        session_id: SessionId::new("session-interaction"),
        agent_session_id: AgentSessionRecordId::new("agent-interaction"),
        sequence: 1,
        status: TurnStatus::Running,
        idempotency_key: "key-interaction".into(),
        started_at: Some(now),
        completed_at: None,
        error: None,
    };
    TurnRepository::insert(&store, &turn).await.unwrap();
    let pending = PendingInteraction {
        id: InteractionId::new("interaction-cli"),
        session_id: SessionId::new("session-interaction"),
        agent_session_id: AgentSessionRecordId::new("agent-interaction"),
        turn_id: turn.id.clone(),
        provider_id: ProviderId::new(ProviderId::CLAUDE),
        payload: InteractionPayload::Question(QuestionRequest {
            id: InteractionId::new("interaction-cli"),
            session_id: SessionId::new("session-interaction"),
            agent_session_id: AgentSessionRecordId::new("agent-interaction"),
            turn_id: turn.id.clone(),
            provider_id: ProviderId::new(ProviderId::CLAUDE),
            title: "Need input".into(),
            questions: Vec::new(),
            expires_at: None,
        }),
        status: InteractionStatus::Pending,
        requested_at: now,
        expires_at: None,
        responded_at: None,
        responder_user_id: None,
        response: None,
    };
    let wait = larkline_contract::ports::durable::TurnTransition {
        turn_id: turn.id.clone(),
        expected: TurnStatus::Running,
        next: TurnStatus::WaitingForUserInput,
        error: None,
    };
    store
        .insert_interaction_with_turn_transition(&pending, Some(&wait))
        .await
        .unwrap();

    let list = run_cli(&home, &["db", "interactions", "list"]);
    let stdout = String::from_utf8_lossy(&list.stdout);
    assert!(list.status.success(), "stdout:\n{stdout}");
    assert!(stdout.contains("interaction-cli"), "stdout:\n{stdout}");
    assert!(stdout.contains("kind=question"), "stdout:\n{stdout}");

    let show = run_cli(&home, &["db", "interactions", "show", "interaction-cli"]);
    let stdout = String::from_utf8_lossy(&show.stdout);
    assert!(show.status.success(), "stdout:\n{stdout}");
    assert!(stdout.contains("Need input"), "stdout:\n{stdout}");

    let cancel = run_cli(
        &home,
        &[
            "db",
            "interactions",
            "cancel",
            "interaction-cli",
            "--operator",
            "operator-1",
            "--reason",
            "no longer needed",
        ],
    );
    let stdout = String::from_utf8_lossy(&cancel.stdout);
    let stderr = String::from_utf8_lossy(&cancel.stderr);
    assert!(
        cancel.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("cancelled interaction") && stdout.contains("turn_updated=true"),
        "stdout:\n{stdout}"
    );
    let audit = run_cli(&home, &["db", "interactions", "audit", "interaction-cli"]);
    let stdout = String::from_utf8_lossy(&audit.stdout);
    assert!(audit.status.success(), "stdout:\n{stdout}");
    assert!(stdout.contains("action=cancel"), "stdout:\n{stdout}");
    assert!(stdout.contains("operator=operator-1"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("reason=no longer needed"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("old=pending"), "stdout:\n{stdout}");
    assert!(stdout.contains("new=cancelled"), "stdout:\n{stdout}");
    let stored = InteractionRepository::get(&store, &pending.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, InteractionStatus::Cancelled);
    assert!(stored.response.as_ref().is_some_and(|response| {
        serde_json::to_string(response)
            .unwrap()
            .contains("operator-1")
    }));
    assert_eq!(
        TurnRepository::get(&store, &turn.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Running
    );
}

#[tokio::test]
async fn db_cleanup_all_profiles_prunes_each_store_and_verify_reports_ok() {
    use chrono::{Duration, Utc};
    use larkline_contract::model::durable::{OutboxEntry, OutboxStatus};
    use larkline_contract::ports::durable::OutboxRepository;
    use larkline_persistence::AppPaths;
    use larkline_persistence::sqlite::SqliteStore;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let config = serde_json::json!({
        "schemaVersion": 2,
        "activeProfile": "alpha",
        "profiles": {
            "alpha": {
                "schemaVersion": 2,
                "agentKind": "claude",
                "preferences": {"outboxAuditRetentionDays": 1}
            },
            "beta": {
                "schemaVersion": 2,
                "agentKind": "codex",
                "preferences": {"outboxAuditRetentionDays": 1}
            }
        }
    });
    fs::write(
        home.join("config.json"),
        serde_json::to_vec_pretty(&config).unwrap(),
    )
    .unwrap();
    let old = Utc::now() - Duration::days(2);
    for profile in ["alpha", "beta"] {
        let paths = AppPaths::resolve(home.clone(), profile).unwrap();
        let store = SqliteStore::open(&paths.runtime_db_file).unwrap();
        OutboxRepository::enqueue(
            &store,
            &OutboxEntry {
                id: format!("outbox-old-{profile}"),
                profile_id: profile.into(),
                conversation_id: None,
                aggregate_id: format!("agg-old-{profile}"),
                aggregate_version: 1,
                destination: "feishu:chat".into(),
                payload: serde_json::json!({"kind":"text","text":"old"}),
                status: OutboxStatus::Sent,
                attempts: 1,
                next_attempt_at: None,
                last_error: None,
                created_at: old,
                sent_at: Some(old),
            },
        )
        .await
        .unwrap();
    }

    let preview = run_cli(&home, &["db", "cleanup", "--all-profiles", "--dry-run"]);
    let stdout = String::from_utf8_lossy(&preview.stdout);
    let stderr = String::from_utf8_lossy(&preview.stderr);
    assert!(
        preview.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("profile alpha: dry-run:"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("profile beta: dry-run:"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("outbox=1"), "stdout:\n{stdout}");

    let cleaned = run_cli(&home, &["db", "cleanup", "--all-profiles"]);
    let stdout = String::from_utf8_lossy(&cleaned.stdout);
    assert!(
        cleaned.status.success(),
        "stdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&cleaned.stderr)
    );
    assert!(
        stdout.contains("profile alpha: cleaned:"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("profile beta: cleaned:"),
        "stdout:\n{stdout}"
    );
    for profile in ["alpha", "beta"] {
        let paths = AppPaths::resolve(home.clone(), profile).unwrap();
        let store = SqliteStore::open(&paths.runtime_db_file).unwrap();
        assert!(
            OutboxRepository::get(&store, &format!("outbox-old-{profile}"))
                .await
                .unwrap()
                .is_none(),
            "profile {profile} old outbox must be cleaned"
        );
    }

    let verify = run_cli(&home, &["db", "verify"]);
    let stdout = String::from_utf8_lossy(&verify.stdout);
    let stderr = String::from_utf8_lossy(&verify.stderr);
    assert!(
        verify.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("verify: ok=true"), "stdout:\n{stdout}");
    assert!(stdout.contains("quick_check=ok"), "stdout:\n{stdout}");
}

#[tokio::test]
async fn db_repair_dry_run_applies_and_verifies_orphans() {
    use larkline_contract::model::durable::TurnOrigin;
    use larkline_contract::ports::durable::TurnRepository;
    use larkline_kernel::domain::{ProfileId, TurnId};
    use larkline_persistence::paths::AppPaths;
    use larkline_persistence::sqlite::SqliteStore;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let config = serde_json::json!({
        "schemaVersion": 2,
        "activeProfile": "test",
        "profiles": {"test": {"schemaVersion": 2, "agentKind": "claude"}}
    });
    fs::write(
        home.join("config.json"),
        serde_json::to_vec(&config).unwrap(),
    )
    .unwrap();
    let paths = AppPaths::resolve(&home, "test").unwrap();
    let store = SqliteStore::open(&paths.runtime_db_file).unwrap();
    TurnRepository::save_origin(
        &store,
        &TurnId::new("turn-missing"),
        &TurnOrigin {
            profile_id: ProfileId::new("test"),
            scope: "chat".into(),
            chat_id: "chat".into(),
            source_message_id: "om".into(),
            reply_mode: "text".into(),
        },
    )
    .await
    .unwrap();
    let verify = run_cli(&home, &["db", "verify"]);
    assert!(!verify.status.success(), "orphans must fail verify");
    let preview = run_cli(&home, &["db", "repair", "--dry-run"]);
    let stdout = String::from_utf8_lossy(&preview.stdout);
    assert!(preview.status.success(), "stdout:\n{stdout}");
    assert!(
        stdout.contains("orphan_rows_removed=1"),
        "stdout:\n{stdout}"
    );
    let repaired = run_cli(&home, &["db", "repair"]);
    let stdout = String::from_utf8_lossy(&repaired.stdout);
    assert!(repaired.status.success(), "stdout:\n{stdout}");
    assert!(
        stdout.contains("repair verify: ok=true"),
        "stdout:\n{stdout}"
    );
    let verify = run_cli(&home, &["db", "verify"]);
    assert!(verify.status.success());
    let vacuum = run_cli(&home, &["db", "repair", "--vacuum"]);
    let stdout = String::from_utf8_lossy(&vacuum.stdout);
    let stderr = String::from_utf8_lossy(&vacuum.stderr);
    assert!(
        vacuum.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("vacuum=ok"), "stdout:\n{stdout}");
    assert!(stdout.contains("indexes_restored=0"), "stdout:\n{stdout}");
    let recreate = run_cli(&home, &["db", "repair", "--recreate-missing"]);
    let stdout = String::from_utf8_lossy(&recreate.stdout);
    let stderr = String::from_utf8_lossy(&recreate.stderr);
    assert!(
        recreate.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("tables_recreated=0"), "stdout:\n{stdout}");
}

#[tokio::test]
async fn db_interactions_list_filters_history_and_paginates() {
    use larkline_contract::ports::durable::InteractionRepository;
    use larkline_kernel::domain::{
        AgentSessionRecordId, InteractionId, InteractionPayload, InteractionStatus,
        PendingInteraction, ProviderId, QuestionRequest, SessionId, TurnId,
    };
    use larkline_persistence::paths::AppPaths;
    use larkline_persistence::sqlite::SqliteStore;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let config = serde_json::json!({
        "schemaVersion": 2,
        "activeProfile": "test",
        "profiles": {"test": {"schemaVersion": 2, "agentKind": "claude"}}
    });
    fs::write(
        home.join("config.json"),
        serde_json::to_vec(&config).unwrap(),
    )
    .unwrap();
    let paths = AppPaths::resolve(&home, "test").unwrap();
    let store = SqliteStore::open(&paths.runtime_db_file).unwrap();
    let now = chrono::Utc::now();
    for (id, status, age_secs) in [
        ("int-history-pending", InteractionStatus::Pending, 0),
        ("int-history-done", InteractionStatus::Responded, 60),
    ] {
        let requested = now - chrono::Duration::seconds(age_secs);
        let question = |id: &str| QuestionRequest {
            id: InteractionId::new(id),
            session_id: SessionId::new("session-1"),
            agent_session_id: AgentSessionRecordId::new("agent-1"),
            turn_id: TurnId::new("turn-1"),
            provider_id: ProviderId::new("claude"),
            title: "Choose".into(),
            questions: Vec::new(),
            expires_at: None,
        };
        InteractionRepository::insert(
            &store,
            &PendingInteraction {
                id: InteractionId::new(id),
                session_id: SessionId::new("session-1"),
                agent_session_id: AgentSessionRecordId::new("agent-1"),
                turn_id: TurnId::new("turn-1"),
                provider_id: ProviderId::new("claude"),
                payload: InteractionPayload::Question(question(id)),
                status,
                requested_at: requested,
                expires_at: None,
                responded_at: (status != InteractionStatus::Pending).then_some(requested),
                responder_user_id: None,
                response: None,
            },
        )
        .await
        .unwrap();
    }
    let filtered = run_cli(
        &home,
        &[
            "db",
            "interactions",
            "list",
            "--all",
            "--status",
            "responded",
        ],
    );
    let stdout = String::from_utf8_lossy(&filtered.stdout);
    assert!(filtered.status.success(), "stdout:\n{stdout}");
    assert!(stdout.contains("int-history-done"), "stdout:\n{stdout}");
    assert!(!stdout.contains("int-history-pending"), "stdout:\n{stdout}");
    let page = run_cli(
        &home,
        &[
            "db",
            "interactions",
            "list",
            "--all",
            "--offset",
            "1",
            "--limit",
            "1",
        ],
    );
    let stdout = String::from_utf8_lossy(&page.stdout);
    assert!(page.status.success(), "stdout:\n{stdout}");
    assert!(stdout.contains("int-history-done"), "stdout:\n{stdout}");
    assert!(!stdout.contains("int-history-pending"), "stdout:\n{stdout}");
}

#[tokio::test]
async fn db_cleanup_all_profiles_discovers_sqlite_profile_configs() {
    use chrono::Utc;
    use larkline_contract::model::durable::{OutboxEntry, OutboxStatus};
    use larkline_contract::ports::durable::OutboxRepository;
    use larkline_persistence::paths::AppPaths;
    use larkline_persistence::sqlite::SqliteStore;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let config = serde_json::json!({
        "schemaVersion": 2,
        "activeProfile": "test",
        "profiles": {"test": {"schemaVersion": 2, "agentKind": "claude"}}
    });
    fs::write(
        home.join("config.json"),
        serde_json::to_vec(&config).unwrap(),
    )
    .unwrap();
    let paths = AppPaths::resolve(&home, "dbonly").unwrap();
    let store = SqliteStore::open(&paths.runtime_db_file).unwrap();
    store
        .upsert_profile_config(
            "dbonly",
            "dbonly",
            &serde_json::json!({
                "schemaVersion": 2,
                "agentKind": "claude",
                "preferences": {"outboxAuditRetentionDays": 1}
            }),
        )
        .unwrap();
    let old = OutboxEntry {
        id: "outbox-dbonly-old".into(),
        profile_id: "dbonly".into(),
        conversation_id: None,
        aggregate_id: "agg-dbonly".into(),
        aggregate_version: 1,
        destination: "feishu:chat".into(),
        payload: serde_json::json!({"kind":"text","text":"x"}),
        status: OutboxStatus::Sent,
        attempts: 1,
        next_attempt_at: None,
        last_error: None,
        created_at: Utc::now() - chrono::Duration::days(3),
        sent_at: Some(Utc::now() - chrono::Duration::days(3)),
    };
    OutboxRepository::enqueue(&store, &old).await.unwrap();
    let cleanup = run_cli(&home, &["db", "cleanup", "--all-profiles", "--dry-run"]);
    let stdout = String::from_utf8_lossy(&cleanup.stdout);
    let stderr = String::from_utf8_lossy(&cleanup.stderr);
    assert!(
        cleanup.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("profile dbonly: dry-run"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("outbox=1"), "stdout:\n{stdout}");
}

#[tokio::test]
async fn db_repair_requires_maintenance_lease_and_all_profiles_skips_locked_profile() {
    use chrono::{Duration, Utc};
    use larkline_contract::model::durable::{OutboxEntry, OutboxStatus};
    use larkline_contract::ports::durable::{DurableMaintenancePort, OutboxRepository};
    use larkline_persistence::AppPaths;
    use larkline_persistence::sqlite::SqliteStore;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let config = serde_json::json!({
        "schemaVersion": 2,
        "activeProfile": "test",
        "profiles": {
            "test": {
                "schemaVersion": 2,
                "agentKind": "claude",
                "preferences": {"outboxAuditRetentionDays": 1}
            },
            "beta": {
                "schemaVersion": 2,
                "agentKind": "codex",
                "preferences": {"outboxAuditRetentionDays": 1}
            }
        }
    });
    fs::write(
        home.join("config.json"),
        serde_json::to_vec_pretty(&config).unwrap(),
    )
    .unwrap();
    let old = Utc::now() - Duration::days(2);
    let mut holder = None;
    for profile in ["test", "beta"] {
        let paths = AppPaths::resolve(home.clone(), profile).unwrap();
        let store = SqliteStore::open(&paths.runtime_db_file).unwrap();
        OutboxRepository::enqueue(
            &store,
            &OutboxEntry {
                id: format!("outbox-leased-{profile}"),
                profile_id: profile.into(),
                conversation_id: None,
                aggregate_id: format!("agg-leased-{profile}"),
                aggregate_version: 1,
                destination: "feishu:chat".into(),
                payload: serde_json::json!({"kind": "text", "text": "old"}),
                status: OutboxStatus::Sent,
                attempts: 1,
                next_attempt_at: None,
                last_error: None,
                created_at: old,
                sent_at: Some(old),
            },
        )
        .await
        .unwrap();
        if profile == "test" {
            assert!(
                store
                    .acquire_maintenance_lease("test-holder", 300)
                    .await
                    .unwrap()
            );
            holder = Some(store);
        }
    }
    let cleanup = run_cli(&home, &["db", "cleanup", "--all-profiles"]);
    let stdout = String::from_utf8_lossy(&cleanup.stdout);
    let stderr = String::from_utf8_lossy(&cleanup.stderr);
    assert!(
        cleanup.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("profile test: skipped (maintenance lease held)"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("profile beta: cleaned:"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("all-profiles: processed=1 skipped=1 failed=0"),
        "stdout:\n{stdout}"
    );
    let beta_paths = AppPaths::resolve(home.clone(), "beta").unwrap();
    let beta_store = SqliteStore::open(&beta_paths.runtime_db_file).unwrap();
    assert!(
        OutboxRepository::get(&beta_store, "outbox-leased-beta")
            .await
            .unwrap()
            .is_none()
    );
    let test_paths = AppPaths::resolve(home.clone(), "test").unwrap();
    let test_store = SqliteStore::open(&test_paths.runtime_db_file).unwrap();
    assert!(
        OutboxRepository::get(&test_store, "outbox-leased-test")
            .await
            .unwrap()
            .is_some()
    );

    let held_diag =
        DurableMaintenancePort::diagnostics(holder.as_ref().expect("lease holder store"))
            .await
            .unwrap();
    assert_eq!(
        held_diag.lease_owner.as_deref(),
        Some("test-holder"),
        "lease must still be held before repair: {held_diag:?}"
    );
    let blocked = run_cli(&home, &["db", "repair"]);
    let stdout = String::from_utf8_lossy(&blocked.stdout);
    let stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        !blocked.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("maintenance lease is held"),
        "stderr:\n{stderr}"
    );
    let holder = holder.take().expect("lease holder");
    holder
        .release_maintenance_lease("test-holder")
        .await
        .unwrap();
    let repaired = run_cli(&home, &["db", "repair"]);
    assert!(
        repaired.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&repaired.stdout),
        String::from_utf8_lossy(&repaired.stderr)
    );
}

#[test]
fn json_outputs_are_machine_readable_for_verify_repair_and_doctor() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let binary = write_fake_claude(dir.path(), "unused");
    write_home(&home, &binary);

    let verify = run_cli(&home, &["db", "verify", "--json"]);
    assert!(
        verify.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let verified: serde_json::Value = serde_json::from_slice(&verify.stdout).unwrap();
    assert_eq!(verified["ok"], true);
    assert_eq!(verified["schema_ok"], true);
    assert_eq!(verified["orphan_total"], 0);

    let repair = run_cli(&home, &["db", "repair", "--json"]);
    assert!(
        repair.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&repair.stderr)
    );
    let repaired: serde_json::Value = serde_json::from_slice(&repair.stdout).unwrap();
    assert_eq!(repaired["dry_run"], false);
    assert_eq!(repaired["verify_ok"], true);
    assert_eq!(repaired["indexes_restored"], 0);

    let doctor = run_cli(&home, &["doctor", "--json"]);
    let checks: serde_json::Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert!(
        checks["checks"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    );
    assert!(checks["summary"]["total"].as_u64().unwrap() > 0);
    assert!(
        checks["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == "runtime store")
    );
}
