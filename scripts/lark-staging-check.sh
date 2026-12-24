#!/usr/bin/env bash
# Repeatable pre-flight and manual staging checklist for a real Lark group.
#
# This script never sends real Lark messages. It verifies local prerequisites
# and prints the manual acceptance steps that require a dedicated test bot/group.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${repo_root}"

missing=0
check_command() {
  local name="$1"
  if command -v "${name}" >/dev/null 2>&1; then
    printf 'OK   %-14s %s\n' "${name}" "$(command -v "${name}")"
  else
    printf 'MISS %-14s required for staging\n' "${name}"
    missing=1
  fi
}

echo "== Lark staging prerequisites =="
check_command cargo
check_command lark-cli
check_command larkline 2>/dev/null || true

for provider in claude codex opencode pi omp; do
  if command -v "${provider}" >/dev/null 2>&1; then
    printf 'OK   %-14s %s\n' "${provider}" "$(command -v "${provider}")"
  else
    printf 'WARN %-14s missing (only needed if this provider is enabled)\n' "${provider}"
  fi
done

echo
echo "== Local pre-flight (larkline doctor) =="
if cargo run -q -p larkline-cli -- doctor; then
  echo "doctor: ok"
else
  echo "doctor: failed; fix the warnings above before staging"
  missing=1
fi

if [ "${missing}" -ne 0 ]; then
  cat <<'EOF'

Blockers:
- Install/login `lark-cli` (used by Lark user identity/group tooling) or ensure it is on PATH.
- Configure a dedicated test bot/group and a temporary larkline profile.
- Re-run this script after the pre-flight passes.
EOF
  exit 1
fi

cat <<'EOF'

== Manual staging acceptance checklist ==
Use a dedicated test group, test bot, temporary larkline profile and throwaway repo.

1. Start `larkline run` against the test profile and confirm startup recovery logs.
2. Group chat: @bot a normal message; confirm streamed/final reply is stored once.
3. Permission: ask the agent to run a shell command that triggers approval; click Allow and then Deny on a second request; confirm only the allowed command runs.
4. `/stop`: start a long tool command and send `/stop`; confirm the active task ends and no late completion reply appears.
5. `/agent` and session settings: switch provider/model between turns and verify `/status`.
6. `/resume`: verify private-chat catalog, search (`/resume search <text>`), page buttons and resume button; confirm group chat hides history details.
7. `/task`: create a task, inspect `/task list` and `/task show`, cancel it, retry it, then restart the bridge and confirm groups/cards/states remain listed with interrupted states marked failed.
8. `/diff`, `/test`, `/build`, `/lint`: verify diff file upload, streaming log card, stop button and final log attachment.
9. Restart `larkline run` mid-run or with pending outbox; verify no duplicate final reply and no silent replay of unknown turns.
10. Check `larkline doctor` and in-chat `/doctor`: storage/WAL, retention, maintenance and unknown-turn diagnostics are present.
EOF
