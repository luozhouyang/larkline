#!/usr/bin/env bash
# Create or verify a dedicated Lark staging group with lark-cli.
#
# Safe by default: without --apply this script only runs a dry-run preview.
# The bot app id can be passed with --app-id, via LARKLINE_APP_ID, or is
# detected from `larkline doctor`.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${repo_root}"

usage() {
  cat <<'EOF'
Usage: scripts/lark-staging-prepare.sh [options]

Options:
  --apply                 Reuse an existing group or create it, then verify
                          bot membership. Without this flag, only preview.
  --name NAME             Group name (default: larkline-staging-test).
                          The same name reuses the existing group.
  --app-id APP_ID         Bot app id to invite (default: LARKLINE_APP_ID or larkline doctor)
  --as user|bot           lark-cli identity used for creation/verification (default: user)
  --chat-id CHAT_ID       Verify an existing oc_xxx group instead of creating one.
                          This is read-only and works without --apply.
  --no-invite-bot         Create the group without inviting the bot.
  --env-out PATH          Write CHAT_ID and APP_ID as shell exports to PATH (mode 600).
  -h, --help              Show this help.

Examples:
  bash scripts/lark-staging-prepare.sh
  bash scripts/lark-staging-prepare.sh --apply
  bash scripts/lark-staging-prepare.sh --chat-id oc_xxx
EOF
}

APPLY=0
GROUP_NAME="larkline-staging-test"
APP_ID="${LARKLINE_APP_ID:-}"
IDENTITY="user"
CHAT_ID=""
NO_INVITE_BOT=0
ENV_OUT=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    --apply)
      APPLY=1
      ;;
    --name)
      [ "$#" -ge 2 ] || { echo "--name requires a value" >&2; exit 2; }
      GROUP_NAME="$2"
      shift
      ;;
    --app-id)
      [ "$#" -ge 2 ] || { echo "--app-id requires a value" >&2; exit 2; }
      APP_ID="$2"
      shift
      ;;
    --as)
      [ "$#" -ge 2 ] || { echo "--as requires user or bot" >&2; exit 2; }
      IDENTITY="$2"
      shift
      ;;
    --chat-id)
      [ "$#" -ge 2 ] || { echo "--chat-id requires a value" >&2; exit 2; }
      CHAT_ID="$2"
      shift
      ;;
    --no-invite-bot)
      NO_INVITE_BOT=1
      ;;
    --env-out)
      [ "$#" -ge 2 ] || { echo "--env-out requires a path" >&2; exit 2; }
      ENV_OUT="$2"
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
  shift
done

case "${IDENTITY}" in
  user|bot) ;;
  *) echo "--as must be user or bot" >&2; exit 2 ;;
esac

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "missing required command: $1" >&2
    exit 1
  fi
}

need_cmd lark-cli
need_cmd jq

detect_app_id() {
  local doctor_output=""
  if command -v larkline >/dev/null 2>&1; then
    doctor_output="$(larkline doctor 2>/dev/null || true)"
  elif command -v cargo >/dev/null 2>&1; then
    doctor_output="$(cargo run -q -p larkline-cli -- doctor 2>/dev/null || true)"
  fi
  printf '%s\n' "${doctor_output}" |
    sed -nE 's/.*app id[[:space:]]+([A-Za-z0-9_]+).*/\1/p' |
    head -n 1
}

if [ -z "${APP_ID}" ] && [ "${NO_INVITE_BOT}" -eq 0 ]; then
  APP_ID="$(detect_app_id)"
fi

if [ "${NO_INVITE_BOT}" -eq 0 ] && [ -z "${APP_ID}" ]; then
  echo "Could not determine bot app id. Pass --app-id or set LARKLINE_APP_ID." >&2
  exit 1
fi

if ! lark-cli whoami >/dev/null 2>&1; then
  echo "lark-cli is not authenticated or not ready. Run 'lark-cli whoami' / login first." >&2
  exit 1
fi

CHAT_ID_PROVIDED=0
GROUP_STATUS=""
if [ -n "${CHAT_ID}" ]; then
  CHAT_ID_PROVIDED=1
  GROUP_STATUS="existing (explicit --chat-id)"
  echo "== Verify existing staging group =="
  echo "chat_id=${CHAT_ID} bot_app_id=${APP_ID:-<not checked>}"
else
  echo "== Look up existing staging group =="
  if ! search_output="$(lark-cli im +chat-search --query "${GROUP_NAME}" --as "${IDENTITY}" --search-types private --chat-modes group --page-all --page-limit 1000 --json)"; then
    echo "lark-cli chat search failed; cannot guarantee idempotence." >&2
    echo "Check lark-cli login/permissions or pass --chat-id oc_xxx." >&2
    exit 1
  fi
  mapfile -t existing_ids < <(printf '%s\n' "${search_output}" | jq -r --arg name "${GROUP_NAME}" '(.data.chats // .chats // .data.data.chats // []) | map(select((.name // "") == $name and ((.chat_status // "normal") == "normal"))) | .[] | .chat_id')
  if [ "${#existing_ids[@]}" -gt 1 ]; then
    echo "Multiple staging groups named '${GROUP_NAME}' already exist:" >&2
    printf '  %s\n' "${existing_ids[@]}" >&2
    echo "Pass --chat-id to choose one, or use a different --name." >&2
    exit 1
  elif [ "${#existing_ids[@]}" -eq 1 ]; then
    CHAT_ID="${existing_ids[0]}"
    GROUP_STATUS="reused"
    echo "Existing group found: chat_id=${CHAT_ID} (name=${GROUP_NAME}); reusing."
  else
    CREATE_ARGS=(im +chat-create --name "${GROUP_NAME}" --type private --as "${IDENTITY}" --json)
    if [ "${NO_INVITE_BOT}" -eq 0 ]; then
      CREATE_ARGS+=(--bots "${APP_ID}")
    fi

    if [ "${APPLY}" -eq 0 ]; then
      echo "== Dry-run group creation =="
      echo "group_name=${GROUP_NAME} identity=${IDENTITY} bot_app_id=${APP_ID:-<none>}"
      lark-cli "${CREATE_ARGS[@]}" --dry-run
      cat <<'EOF'

Dry-run complete; no group was created. Re-run with --apply to create it.
EOF
      exit 0
    fi

    echo "== Create staging group =="
    create_output="$(lark-cli "${CREATE_ARGS[@]}")"
    printf '%s\n' "${create_output}"
    CHAT_ID="$(printf '%s\n' "${create_output}" | jq -r '.data.chat_id // .chat_id // .data.data.chat_id // empty')"
    if [ -z "${CHAT_ID}" ]; then
      echo "Could not find chat_id in lark-cli create output." >&2
      exit 1
    fi
    GROUP_STATUS="created"
  fi
fi

load_members_output() {
  lark-cli im +chat-members-list --chat-id "${CHAT_ID}" --as "${IDENTITY}" --member-types bot --page-all --page-limit 0 --json
}

bot_membership_present() {
  local members_output
  if ! members_output="$(load_members_output)"; then
    printf '%s\n' "${members_output}" >&2
    return 2
  fi
  printf '%s\n' "${members_output}" | jq -e --arg app "${APP_ID}" '((.data.bots // .bots // .data.data.bots // []) | any((.app_id // .member_id // .id // "") == $app))' >/dev/null 2>&1
}

if [ "${NO_INVITE_BOT}" -eq 0 ] && [ -n "${APP_ID}" ]; then
  echo
  echo "== Verify bot membership =="
  membership_rc=0
  bot_membership_present || membership_rc=$?
  if [ "${membership_rc}" -eq 2 ]; then
    echo "Could not list members for ${CHAT_ID}." >&2
    exit 1
  fi
  if [ "${membership_rc}" -ne 0 ]; then
    if [ "${CHAT_ID_PROVIDED}" -eq 1 ]; then
      echo "Bot ${APP_ID} was not found in group ${CHAT_ID}." >&2
      echo "Add the bot manually or create/manage it without --chat-id." >&2
      exit 1
    elif [ "${APPLY}" -eq 1 ]; then
      echo "Bot ${APP_ID} not present; adding to ${CHAT_ID}..."
      lark-cli im chat.members create --chat-id "${CHAT_ID}" --member-id-type app_id \
        --data "$(jq -nc --arg app "${APP_ID}" '{id_list: [$app]}')" --as "${IDENTITY}"
      membership_rc=0
      bot_membership_present || membership_rc=$?
      if [ "${membership_rc}" -ne 0 ]; then
        echo "Bot ${APP_ID} could not be added to group ${CHAT_ID}." >&2
        echo "Check the app bot is published/available and has permission to be added to groups." >&2
        exit 1
      fi
    else
      echo "Bot ${APP_ID} is not in existing group ${CHAT_ID}; --apply would add it."
      echo "Dry-run complete; no group or membership changes made."
      exit 0
    fi
  fi
  echo "bot ${APP_ID}: present in ${CHAT_ID}"
fi

if [ -n "${ENV_OUT}" ]; then
  umask 077
  {
    printf 'export LARKLINE_STAGING_CHAT_ID=%q\n' "${CHAT_ID}"
    if [ -n "${APP_ID}" ]; then
      printf 'export LARKLINE_STAGING_APP_ID=%q\n' "${APP_ID}"
    fi
  } > "${ENV_OUT}"
  chmod 600 "${ENV_OUT}"
  echo "wrote ${ENV_OUT}"
fi

cat <<EOF

== Staging group ready ==
  status:  ${GROUP_STATUS}
  name:    ${GROUP_NAME}
  chat_id: ${CHAT_ID}
  bot:     ${APP_ID:-<none>}

Next:
  1. Use a dedicated staging larkline profile (not a personal production profile).
  2. Start the bridge: cargo run -q -p larkline-cli -- --profile staging run
  3. In the group: @<bot-name> Reply with STAGING-OK
  4. Run the manual checklist printed by scripts/lark-staging-check.sh.
EOF
