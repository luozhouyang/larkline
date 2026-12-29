#![cfg(unix)]

use std::path::Path;

use larkline_contract::ports::agent::SessionOperation;

use super::{PiNativeConfig, execute};

fn fake_pi(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join("fake-pi");
    let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"compact"'*)
      printf '{"id":"%s","type":"response","command":"compact","success":true,"data":{"summary":"short","tokensBefore":100,"estimatedTokensAfter":30}}\n' "$id"
      ;;
    *'"type":"get_session_stats"'*)
      printf '{"id":"%s","type":"response","command":"get_session_stats","success":true,"data":{"tokens":{"input":10,"output":5,"cacheRead":2},"cost":0.5,"contextUsage":{"tokens":50,"contextWindow":200}}}\n' "$id"
      ;;
    *'"type":"clone"'*)
      printf '{"id":"%s","type":"response","command":"clone","success":true,"data":{"cancelled":false}}\n' "$id"
      ;;
    *'"type":"get_state"'*)
      printf '{"id":"%s","type":"response","command":"get_state","success":true,"data":{"sessionId":"forked-sid"}}\n' "$id"
      ;;
    *'"type":"export_html"'*)
      printf '{"id":"%s","type":"response","command":"export_html","success":true,"data":{"path":"/tmp/fake-export.html"}}\n' "$id"
      ;;
  esac
done
"#;
    std::fs::write(&path, script).expect("write fake pi");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

#[tokio::test]
async fn pi_rpc_operations_parse_compact_stats_fork_and_export() {
    let dir = tempfile::tempdir().unwrap();
    let config = PiNativeConfig::default().with_binary(fake_pi(dir.path()));

    let compact = execute(
        &config,
        dir.path(),
        Some("native-1"),
        None,
        SessionOperation::Compact {
            instructions: Some("keep tests".into()),
        },
    )
    .await
    .unwrap();
    assert!(compact.message.contains("100"));
    assert!(compact.message.contains("30"));

    let stats = execute(
        &config,
        dir.path(),
        Some("native-1"),
        None,
        SessionOperation::GetStats,
    )
    .await
    .unwrap();
    assert_eq!(stats.context_used, Some(50));
    assert_eq!(stats.context_size, Some(200));
    let usage = stats.usage.expect("usage");
    assert_eq!(usage.input_tokens, Some(10));
    assert_eq!(usage.output_tokens, Some(5));
    assert_eq!(usage.cached_input_tokens, Some(2));
    assert_eq!(usage.cost_usd, Some(0.5));

    let fork = execute(
        &config,
        dir.path(),
        Some("native-1"),
        None,
        SessionOperation::Fork,
    )
    .await
    .unwrap();
    assert_eq!(fork.native_session_id.as_deref(), Some("forked-sid"));

    let export = execute(
        &config,
        dir.path(),
        Some("native-1"),
        None,
        SessionOperation::ExportHtml,
    )
    .await
    .unwrap();
    assert_eq!(export.path.as_deref(), Some("/tmp/fake-export.html"));
}

#[tokio::test]
async fn pi_undo_is_explicitly_unsupported() {
    let dir = tempfile::tempdir().unwrap();
    let config = PiNativeConfig::default().with_binary(fake_pi(dir.path()));
    let error = execute(
        &config,
        dir.path(),
        Some("native-1"),
        None,
        SessionOperation::Undo,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.kind,
        Some(larkline_kernel::domain::AgentErrorKind::Unsupported)
    );
}
