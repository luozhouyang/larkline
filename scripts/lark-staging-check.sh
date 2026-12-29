#!/usr/bin/env bash
# Repeatable pre-flight and manual staging checklist for a real Lark group.
#
# This script never sends real Lark messages. It verifies local prerequisites
# and prints the manual acceptance steps that require a dedicated test bot/group.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${repo_root}"

missing_items=()
mark_missing() {
  missing_items+=("$1")
  printf 'MISS %-14s %s\n' "$2" "$1"
}
check_command() {
  local name="$1"
  if command -v "${name}" >/dev/null 2>&1; then
    printf 'OK   %-14s %s\n' "${name}" "$(command -v "${name}")"
  else
    mark_missing "${name} is required for staging" "${name}"
  fi
}

echo "== Lark staging prerequisites =="
check_command cargo
check_command lark-cli

if [ -n "${LARKLINE_BIN:-}" ]; then
  if [ -x "${LARKLINE_BIN}" ]; then
    LARKLINE=("${LARKLINE_BIN}")
    printf 'OK   %-14s %s (LARKLINE_BIN)\n' larkline "${LARKLINE_BIN}"
  else
    mark_missing "LARKLINE_BIN is not executable: ${LARKLINE_BIN}" larkline
    LARKLINE=()
  fi
elif command -v larkline >/dev/null 2>&1; then
  LARKLINE=("$(command -v larkline)")
  printf 'OK   %-14s %s\n' larkline "${LARKLINE[0]}"
elif command -v cargo >/dev/null 2>&1; then
  LARKLINE=(cargo run -q --bin larkline --)
  printf 'OK   %-14s %s\n' larkline "cargo run -q --bin larkline --"
else
  mark_missing "larkline binary or cargo is required for staging" larkline
  LARKLINE=()
fi

for entry in claude:claude codex:codex opencode:opencode pi:pi omp:omp antigravity:agy copilot:copilot qwen:qwen cursor:cursor-agent kimi:kimi kiro:kiro-cli goose:goose; do
  provider="${entry%%:*}"
  binary="${entry##*:}"
  if command -v "${binary}" >/dev/null 2>&1; then
    printf 'OK   %-14s %s\n' "${provider}" "$(command -v "${binary}")"
  else
    printf 'WARN %-14s missing (only needed if this provider is enabled)\n' "${provider}"
  fi
done

echo
echo "== Local pre-flight (larkline doctor) =="
if [ "${#LARKLINE[@]}" -eq 0 ]; then
  echo "doctor: skipped (larkline unavailable)"
else
  if "${LARKLINE[@]}" doctor; then
    echo "doctor: ok"
  else
    echo "doctor: failed; fix the errors above before staging"
    mark_missing "larkline doctor failed; resolve its errors before staging" doctor
  fi
fi

if [ "${#missing_items[@]}" -ne 0 ]; then
  echo
  echo "Blockers:"
  for item in "${missing_items[@]}"; do
    printf ' - %s\n' "${item}"
  done
  echo " - Re-run this script after the pre-flight passes."
  exit 1
fi

cat <<'EOF'

Next manual steps (not automated):
- Confirm `lark-cli` is logged in with access to the dedicated test bot/group.
- Configure a temporary larkline profile for staging; do not point staging at personal groups.
EOF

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
