#!/usr/bin/env bash
# Local end-to-end validation for real ACP providers, using a local LLM proxy
# with a free OpenAI-compatible model.
#
# What it does:
#   1. Installs missing provider CLIs when --no-install is not passed.
#   2. Creates isolated per-provider proxy configs (no global config edits).
#   3. Runs `larkline doctor --json` in a temporary profile and checks each
#      selected provider's real ACP initialize handshake.
#   4. Runs the opt-in real_agents smoke/multi/resume scenarios for providers
#      that can be driven through the proxy.
#   5. Runs the opt-in real_agent_commands probe and command unit tests.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${repo_root}"
export PATH="${HOME}/.local/bin:${PATH}"

PROXY_URL="${LLM_PROXY_URL:-http://127.0.0.1:3425/v1}"
MODEL="${LARKLINE_REAL_PROXY_MODEL:-opencode-go/iceman-contributor-free}"
PROVIDERS="${LARKLINE_REAL_PROVIDERS:-qwen,copilot,kimi,goose,opencode}"
DOCTOR_PROVIDERS="${LARKLINE_REAL_DOCTOR_PROVIDERS:-opencode,antigravity,copilot,qwen,cursor,kimi,kiro,goose}"
SCENARIOS="${LARKLINE_REAL_AGENT_SCENARIO:-smoke}"
COMMAND_PROVIDER="${LARKLINE_REAL_COMMAND_PROVIDER:-}"
INSTALL=1
RUN_SMOKE=1
RUN_COMMANDS=1
SKIP_COMMAND_UNIT=0
SMOKE_ALL=0
KEEP_TEMP=0
LARKLINE_BIN="${LARKLINE_BIN:-}"
PROVIDERS_SET=0
DOCTOR_PROVIDERS_SET=0

usage() {
  cat <<'EOF'
Usage: scripts/real-agent-check.sh [options]

Options:
  --proxy-url URL          OpenAI-compatible proxy base URL
                           (default: $LLM_PROXY_URL or http://127.0.0.1:3425/v1)
  --model ID               Free proxy model id
                           (default: $LARKLINE_REAL_PROXY_MODEL or opencode-go/iceman-contributor-free)
  --providers LIST         Comma-separated providers used for smoke tests
                           (default: qwen,copilot,kimi,goose,opencode)
  --doctor-providers LIST  Providers checked with `larkline doctor`
                           (default: all built-ins + seven ACP presets)
  --scenario LIST          real_agents scenario(s): smoke,multi,resume,tools,
                           permission,cancel,all (default: smoke)
  --command-provider ID    Provider for the real command-surface probe
                           (default: first smoke provider)
  --no-install             Do not install missing CLIs
  --no-smoke               Skip real_agents turns
  --no-commands            Skip the real command probe and command unit tests
  --no-command-unit        Skip the fast fake-adapter command unit tests
  --smoke-all              Also attempt smoke for cursor/kiro/antigravity using
                           their existing local authentication
  --keep-temp              Keep generated temp configs/logs and print the path
  --larkline-bin PATH      Use an existing larkline binary instead of building
  -h, --help               Show this help

Examples:
  bash scripts/real-agent-check.sh
  bash scripts/real-agent-check.sh --providers qwen,goose --scenario smoke,resume
  bash scripts/real-agent-check.sh --no-install --providers opencode --no-commands

Environment:
  OPENAI_API_KEY           Optional bearer token for the local proxy. If unset,
                           a placeholder is used.
  LARKLINE_REAL_<P>_BIN    Optional binary override for provider <P>.
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --proxy-url)
      [ "$#" -ge 2 ] || { echo "--proxy-url requires a value" >&2; exit 2; }
      PROXY_URL="$2"
      shift
      ;;
    --model)
      [ "$#" -ge 2 ] || { echo "--model requires a value" >&2; exit 2; }
      MODEL="$2"
      shift
      ;;
    --providers)
      [ "$#" -ge 2 ] || { echo "--providers requires a value" >&2; exit 2; }
      PROVIDERS="$2"
      PROVIDERS_SET=1
      shift
      ;;
    --doctor-providers)
      [ "$#" -ge 2 ] || { echo "--doctor-providers requires a value" >&2; exit 2; }
      DOCTOR_PROVIDERS="$2"
      DOCTOR_PROVIDERS_SET=1
      shift
      ;;
    --scenario)
      [ "$#" -ge 2 ] || { echo "--scenario requires a value" >&2; exit 2; }
      SCENARIOS="$2"
      shift
      ;;
    --command-provider)
      [ "$#" -ge 2 ] || { echo "--command-provider requires a value" >&2; exit 2; }
      COMMAND_PROVIDER="$2"
      shift
      ;;
    --no-install)
      INSTALL=0
      ;;
    --no-smoke)
      RUN_SMOKE=0
      ;;
    --no-commands)
      RUN_COMMANDS=0
      SKIP_COMMAND_UNIT=1
      ;;
    --no-command-unit)
      SKIP_COMMAND_UNIT=1
      ;;
    --smoke-all)
      SMOKE_ALL=1
      ;;
    --keep-temp)
      KEEP_TEMP=1
      ;;
    --larkline-bin)
      [ "$#" -ge 2 ] || { echo "--larkline-bin requires a value" >&2; exit 2; }
      LARKLINE_BIN="$2"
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

if [ "${PROVIDERS_SET}" -eq 1 ] && [ "${DOCTOR_PROVIDERS_SET}" -eq 0 ]; then
  DOCTOR_PROVIDERS="${PROVIDERS}"
fi
if [ -z "${COMMAND_PROVIDER}" ]; then
  COMMAND_PROVIDER="${PROVIDERS%%,*}"
fi

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "missing required command: $1" >&2
    exit 1
  fi
}

csv_items() {
  tr ',' '\n' <<<"$1" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//' | sed '/^$/d'
}

provider_binary() {
  case "$1" in
    opencode) printf 'opencode\n' ;;
    claude) printf 'claude\n' ;;
    codex) printf 'codex\n' ;;
    pi) printf 'pi\n' ;;
    omp) printf 'omp\n' ;;
    antigravity) printf 'agy\n' ;;
    copilot) printf 'copilot\n' ;;
    qwen) printf 'qwen\n' ;;
    cursor) printf 'cursor-agent\n' ;;
    kimi) printf 'kimi\n' ;;
    kiro) printf 'kiro-cli\n' ;;
    goose) printf 'goose\n' ;;
    *) printf '%s\n' "$1" ;;
  esac
}

is_proxy_provider() {
  case "$1" in
    opencode|qwen|copilot|kimi|goose) return 0 ;;
    *) return 1 ;;
  esac
}

install_provider() {
  local provider="$1"
  local binary
  binary="$(provider_binary "${provider}")"
  if command -v "${binary}" >/dev/null 2>&1; then
    echo "OK   ${provider}: already installed at $(command -v "${binary}")"
    return 0
  fi
  if [ "${INSTALL}" -ne 1 ]; then
    echo "WARN ${provider}: missing ${binary} (--no-install)"
    return 0
  fi
  echo "INSTALL ${provider}: ${binary} not found; installing..."
  case "${provider}" in
    opencode)
      curl -fsSL https://opencode.ai/install | bash
      ;;
    qwen)
      need_cmd npm
      npm install -g --prefix "${HOME}/.local" @qwen-code/qwen-code
      ;;
    copilot)
      need_cmd npm
      npm install -g --prefix "${HOME}/.local" @github/copilot
      ;;
    kimi)
      need_cmd npm
      npm install -g --prefix "${HOME}/.local" @moonshot-ai/kimi-code
      ;;
    cursor)
      curl -fsSL https://cursor.com/install | bash
      ;;
    kiro)
      curl -fsSL https://cli.kiro.dev/install | bash -s -- --no-modify-path --force
      ;;
    goose)
      curl -fsSL https://github.com/aaif-goose/goose/releases/download/stable/download_cli.sh |
        CONFIGURE=false GOOSE_BIN_DIR="${HOME}/.local/bin" bash
      ;;
    antigravity)
      curl -fsSL https://antigravity.google/cli/install.sh | bash
      ;;
    *)
      echo "WARN ${provider}: no installer recipe for this provider" >&2
      return 1
      ;;
  esac
  if command -v "${binary}" >/dev/null 2>&1; then
    echo "OK   ${provider}: installed at $(command -v "${binary}")"
  else
    echo "WARN ${provider}: installation finished but ${binary} is not on PATH (${PATH})" >&2
    return 1
  fi
}

need_cmd curl
need_cmd jq
need_cmd cargo

if [ "${RUN_SMOKE}" -eq 1 ] || [ "${RUN_COMMANDS}" -eq 1 ]; then
  if ! curl -fsS -m 5 -H "Authorization: Bearer ${OPENAI_API_KEY:-local-proxy}" "${PROXY_URL%/}/models" >/dev/null; then
    echo "LLM proxy is not reachable at ${PROXY_URL%/}/models" >&2
    exit 1
  fi
fi

# Ensure every selected provider binary is present (unless --no-install).
declare -A SEEN_INSTALL=()
while IFS= read -r provider; do
  [ -n "${provider}" ] || continue
  if [ -z "${SEEN_INSTALL[${provider}]:-}" ]; then
    SEEN_INSTALL["${provider}"]=1
    install_provider "${provider}" || true
  fi
done < <(csv_items "${DOCTOR_PROVIDERS},${PROVIDERS}")

TMP_ROOT="$(mktemp -d)"
cleanup() {
  if [ "${KEEP_TEMP}" -eq 1 ]; then
    echo "Temp artifacts kept at: ${TMP_ROOT}"
  else
    rm -rf "${TMP_ROOT}"
  fi
}
trap cleanup EXIT

PROXY_KEY="${OPENAI_API_KEY:-local-proxy}"
export OPENAI_API_KEY="${PROXY_KEY}"
export OPENAI_BASE_URL="${PROXY_URL}"

# Isolated Qwen Code model-provider config.
mkdir -p "${TMP_ROOT}/qwen-home" "${TMP_ROOT}/copilot-home" "${TMP_ROOT}/kimi-home"
jq -n --arg model "${MODEL}" --arg url "${PROXY_URL}" '
  {
    modelProviders: {
      openai: [
        {
          id: $model,
          name: "Local Proxy Free",
          baseUrl: $url,
          envKey: "OPENAI_API_KEY"
        }
      ]
    },
    security: { auth: { selectedType: "openai" } },
    model: { name: $model }
  }
' >"${TMP_ROOT}/qwen-home/settings.json"
chmod 600 "${TMP_ROOT}/qwen-home/settings.json"

# Isolated Kimi Code provider config.
cat >"${TMP_ROOT}/kimi-home/config.toml" <<EOF
default_model = "proxy-free"
default_permission_mode = "manual"

[providers.proxy]
type = "openai"
base_url = "${PROXY_URL}"
api_key_env = "OPENAI_API_KEY"

[models."proxy-free"]
provider = "proxy"
model = "${MODEL}"
max_context_size = 1000000
capabilities = ["thinking", "tool_use"]
EOF

# Isolated OpenCode config with the same OpenAI-compatible provider.
jq -n --arg model "${MODEL}" --arg url "${PROXY_URL}" --arg key "${PROXY_KEY}" '
  {
    model: ("proxy/" + $model),
    providers: {
      proxy: {
        name: "proxy",
        package: "aisdk:@ai-sdk/openai-compatible",
        compatibility: { supportsPromptCacheKey: true },
        settings: { baseURL: $url, apiKey: $key },
        models: {
          ($model): {
            name: "Local Proxy Free",
            capabilities: { input: ["text"], output: ["text"], tools: true },
            limit: { context: 917504, output: 131072 },
            variants: []
          }
        }
      }
    }
  }
' >"${TMP_ROOT}/opencode.json"
chmod 600 "${TMP_ROOT}/opencode.json"

configure_provider() {
  local provider="$1"
  case "${provider}" in
    opencode)
      export OPENCODE_CONFIG="${TMP_ROOT}/opencode.json"
      export LARKLINE_REAL_OPENCODE_MODEL="proxy/${MODEL}"
      ;;
    qwen)
      export QWEN_HOME="${TMP_ROOT}/qwen-home"
      export LARKLINE_REAL_QWEN_MODEL="${MODEL}"
      ;;
    copilot)
      export COPILOT_HOME="${TMP_ROOT}/copilot-home"
      export COPILOT_PROVIDER_BASE_URL="${PROXY_URL}"
      export COPILOT_PROVIDER_API_KEY="${PROXY_KEY}"
      export COPILOT_PROVIDER_TYPE=openai
      export COPILOT_MODEL="${MODEL}"
      export COPILOT_PROVIDER_MODEL_ID="${MODEL}"
      export COPILOT_PROVIDER_WIRE_MODEL="${MODEL}"
      export LARKLINE_REAL_COPILOT_MODEL="${MODEL}"
      ;;
    kimi)
      export KIMI_CODE_HOME="${TMP_ROOT}/kimi-home"
      export LARKLINE_REAL_KIMI_MODEL="proxy-free"
      ;;
    goose)
      export GOOSE_PROVIDER=openai
      export GOOSE_PROVIDER__TYPE=openai
      export GOOSE_PROVIDER__HOST="${PROXY_URL}"
      export GOOSE_PROVIDER__API_KEY="${PROXY_KEY}"
      export GOOSE_MODEL="${MODEL}"
      export LARKLINE_REAL_GOOSE_MODEL="${MODEL}"
      ;;
    *)
      return 1
      ;;
  esac
}

FAILED=()
PASSED=()

# ---------------------------------------------------------------------------
# 1. ACP initialize handshake checks via `larkline doctor`.
# ---------------------------------------------------------------------------
echo
echo "== ACP initialize checks =="
doctor_enabled_json="$(csv_items "${DOCTOR_PROVIDERS}" | jq -R . | jq -s .)"
first_doctor_provider="$(csv_items "${DOCTOR_PROVIDERS}" | head -n 1)"
mkdir -p "${TMP_ROOT}/larkline-home"
jq -n --arg agent "${first_doctor_provider:-opencode}" --argjson enabled "${doctor_enabled_json}" '
  {
    schemaVersion: 2,
    activeProfile: "check",
    profiles: {
      check: {
        schemaVersion: 2,
        agentKind: $agent,
        agents: { enabled: $enabled }
      }
    }
  }
' >"${TMP_ROOT}/larkline-home/config.json"

if [ -z "${LARKLINE_BIN}" ]; then
  cargo build -q -p larkline-cli
  target_dir="$(cargo metadata --no-deps --format-version 1 | jq -r .target_directory)"
  LARKLINE_BIN="${target_dir}/debug/larkline"
fi
if [ ! -x "${LARKLINE_BIN}" ]; then
  echo "larkline binary is not executable: ${LARKLINE_BIN}" >&2
  exit 1
fi

if ! LARKLINE_HOME="${TMP_ROOT}/larkline-home" "${LARKLINE_BIN}" doctor --json >"${TMP_ROOT}/doctor.json" 2>"${TMP_ROOT}/doctor.err"; then
  # Missing credentials are expected in this isolated temp profile; the
  # per-agent checks below are what this script validates.
  :
fi
if ! jq -e '.checks | type == "array"' "${TMP_ROOT}/doctor.json" >/dev/null 2>&1; then
  echo "FAIL doctor did not return JSON" >&2
  cat "${TMP_ROOT}/doctor.err" >&2
  FAILED+=("doctor-json")
else
  while IFS= read -r provider; do
    [ -n "${provider}" ] || continue
    binary="$(provider_binary "${provider}")"
    status="$(jq -r --arg name "agent:${binary}" '.checks[] | select(.name == $name) | .status' "${TMP_ROOT}/doctor.json" | head -n 1)"
    detail="$(jq -r --arg name "agent:${binary}" '.checks[] | select(.name == $name) | .detail' "${TMP_ROOT}/doctor.json" | head -n 1)"
    if [ "${status}" = "ok" ]; then
      printf 'OK   %-12s %s\n' "${provider}" "${detail}"
      PASSED+=("doctor:${provider}")
    else
      printf 'FAIL %-12s %s\n' "${provider}" "${detail:-no agent check reported}"
      FAILED+=("doctor:${provider}")
    fi
  done < <(csv_items "${DOCTOR_PROVIDERS}")
fi

# ---------------------------------------------------------------------------
# 2. Real provider turns through the proxy.
# ---------------------------------------------------------------------------
if [ "${RUN_SMOKE}" -eq 1 ]; then
  echo
  echo "== Real provider turns (${SCENARIOS}) =="
  while IFS= read -r provider; do
    [ -n "${provider}" ] || continue
    binary="$(provider_binary "${provider}")"
    if ! command -v "${binary}" >/dev/null 2>&1; then
      echo "FAIL ${provider}: binary ${binary} unavailable"
      FAILED+=("smoke:${provider}")
      continue
    fi
    if ! is_proxy_provider "${provider}"; then
      if [ "${SMOKE_ALL}" -eq 1 ]; then
        :
      else
        echo "SKIP ${provider}: no proxy adapter; doctor handshake already checked"
        continue
      fi
    fi
    test_name="real_acp_preset_roundtrip"
    if [ "${provider}" = "opencode" ]; then
      test_name="real_opencode_roundtrip"
    fi
    echo "-- ${provider} (${test_name}, scenario=${SCENARIOS})"
    if (
      if is_proxy_provider "${provider}"; then
        configure_provider "${provider}"
      fi
      LARKLINE_REAL_TESTS=1 \
      LARKLINE_REAL_PROVIDER="${provider}" \
      LARKLINE_REAL_AGENT_SCENARIO="${SCENARIOS}" \
      cargo test -p larkline-agent --test real_agents "${test_name}" -- --ignored --test-threads=1 --nocapture
    ); then
      PASSED+=("smoke:${provider}")
    else
      echo "FAIL ${provider}: real agent scenario failed"
      FAILED+=("smoke:${provider}")
    fi
  done < <(csv_items "${PROVIDERS}")
fi

# ---------------------------------------------------------------------------
# 3. Command surface checks.
# ---------------------------------------------------------------------------
if [ "${RUN_COMMANDS}" -eq 1 ]; then
  echo
  echo "== Command surface =="
  if [ "${SKIP_COMMAND_UNIT}" -eq 0 ]; then
    if cargo test -p larkline-core --lib commands::tests; then
      PASSED+=("commands:unit")
    else
      echo "FAIL command unit tests failed"
      FAILED+=("commands:unit")
    fi
  fi
  if ! is_proxy_provider "${COMMAND_PROVIDER}"; then
    echo "SKIP real command probe for ${COMMAND_PROVIDER}: no proxy adapter"
  elif [ "$(provider_binary "${COMMAND_PROVIDER}")" ] && ! command -v "$(provider_binary "${COMMAND_PROVIDER}")" >/dev/null 2>&1; then
    echo "FAIL real command probe: $(provider_binary "${COMMAND_PROVIDER}") unavailable"
    FAILED+=("commands:real:${COMMAND_PROVIDER}")
  else
    echo "-- ${COMMAND_PROVIDER} command probe"
    if (
      configure_provider "${COMMAND_PROVIDER}"
      LARKLINE_REAL_TESTS=1 \
      LARKLINE_REAL_PROVIDER="${COMMAND_PROVIDER}" \
      cargo test -p larkline-cli --test real_agent_commands real_provider_command_surface -- --ignored --nocapture
    ); then
      PASSED+=("commands:real:${COMMAND_PROVIDER}")
    else
      echo "FAIL real command probe for ${COMMAND_PROVIDER}"
      FAILED+=("commands:real:${COMMAND_PROVIDER}")
    fi
  fi
fi

echo
echo "== Summary =="
for item in "${PASSED[@]:-}"; do
  [ -n "${item}" ] && echo "PASS ${item}"
done
if [ "${#FAILED[@]}" -gt 0 ]; then
  for item in "${FAILED[@]}"; do
    echo "FAIL ${item}"
  done
  echo "${#FAILED[@]} check(s) failed"
  exit 1
fi
echo "All selected checks passed"
