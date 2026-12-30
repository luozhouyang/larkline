<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/larkline-logo-dark.png">
    <img src="assets/larkline-logo-light.png" alt="Larkline logo — a lark pulling a tether line" width="520">
  </picture>
</p>

# larkline

larkline is a single static Rust binary that connects Feishu / Lark chats with local coding agents. Start the bridge, bind a PersonalAgent app by QR code, and talk to Claude Code, Codex, OpenCode, Pi Coding Agent, Oh My Pi, or a built-in/custom ACP agent from a DM, group chat, topic, or document comment. larkline spawns your existing CLI; it does not bundle a model runtime, Node.js, or npm.

[Full documentation](https://luozhouyang.com/en/larkline/) · [中文文档](https://luozhouyang.com/larkline/) · [中文 README](./README.zh.md) · [Product walkthrough](https://larkcommunity.feishu.cn/docx/OaRIdFIRFoLM3xxTmKwcetHqn5e)

![larkline architecture: Feishu / Lark, the bridge, local agents and the working directory](assets/architecture.png)

*The bridge is the only long-running process. Agents are local child processes; durable state lives under `~/.larkline`.*

## Core features

- **One driver model, built-in and custom agents.** Claude Code, Codex, OpenCode (ACP), Pi Coding Agent (JSONL RPC), Oh My Pi (ACP), and seven built-in ACP presets (Antigravity CLI, GitHub Copilot CLI, Qwen Code, Cursor CLI, Kimi Code CLI, Kiro CLI, Goose) share one event and interaction pipeline; all built-in providers and newly added custom providers are enabled by default. Any other ACP agent can be added from `config.json` under `agents.providers.<id>` without recompiling. Disable providers or switch per session.
- **Sessions as group chats.** `/new` creates a new group chat and binds a session to it, with its own project/working directory, agent, model, and reasoning effort. `/session` shows or changes those settings; `/cd`, `/pwd`, and `/ws` manage projects and directories.
- **Streaming cards with stop and rollover.** The answer and a compact tool summary update on one card while the agent works, with a stop button. When Feishu's ten-minute streaming-card limit approaches, larkline rolls progress over to a fresh card at about 8.5 minutes. Oversized final answers are split across consecutive continuation cards instead of being truncated.
- **Approvals and questions as cards.** Agent permission requests, Codex/Claude/Pi tool approvals, user questions, and ACP forms become Feishu cards with buttons or inputs. Only the run's initiator can answer; timeouts and failures deny or cancel fail-closed.
- **Durable runtime and recovery.** Turns, events, interactions, sessions, and outbox entries are persisted to `runtime.sqlite3`. Startup recovery handles interrupted turns and unknown outcomes without replaying prompts; the outbox retries final replies; `larkline db` exposes verification, cleanup, outbox, interaction, and unknown-turn operations.
- **Task orchestration and dev workflows.** `/task` plans a goal into subtasks and runs them through the same runtime, optionally in isolated Git worktrees with apply/revert actions. `/diff`, `/project`, `/test`, `/build`, `/lint`, `/pr`, and `/ci` operate on the current project from chat.
- **Cloud-doc comments and meetings.** `@`-mention the bot in supported document comments (`doc`, `docx`, `sheet`, `file`); an opt-in meeting agent can join meetings, answer questions, and summarize live transcripts.
- **Multiple profiles and OS services.** Run one profile or many on one machine with launchd, systemd, or Task Scheduler integration. App Secrets stay in an encrypted local keystore, never plaintext in `config.json`.

## Requirements

- macOS, Linux, or Windows.
- At least one local coding agent installed and logged in:
  - Claude Code: `claude`
  - Codex CLI: `codex`
  - OpenCode: `opencode` with ACP support (`opencode acp --help`); log in with `opencode auth login`
  - Pi Coding Agent: `pi`
  - Oh My Pi: `omp`
- Built-in ACP presets (enabled by default; disable a provider with `agents.providers.<id>.enabled: false` or a subset in `agents.enabled`):
  - Antigravity CLI: `agy` (`--process-per-session`)
  - GitHub Copilot CLI: `copilot`
  - Qwen Code: `qwen`
  - Cursor CLI: `cursor-agent`
  - Kimi Code CLI: `kimi`
  - Kiro CLI: `kiro-cli`
  - Goose: `goose`
- A Feishu / Lark **PersonalAgent** app. `larkline onboard` can create and bind one through the QR flow.
- Network access from the bridge host to Feishu / Lark.

Each agent CLI keeps its own installation requirements. larkline only starts the local binary.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/luozhouyang/larkline/main/install.sh -o /tmp/larkline-install.sh
sh /tmp/larkline-install.sh
```

The installer downloads the matching release asset, verifies `SHA256SUMS` when present, and writes to `~/.local/bin` by default (no `sudo`). Save the script first so you can inspect it before running it.

Pin a release or choose the destination:

```bash
sh /tmp/larkline-install.sh --version <version>
sh /tmp/larkline-install.sh --dir "$HOME/bin"
```

Release assets cover macOS universal, Linux x86_64/aarch64 (static musl), and Windows x86_64. On Windows, extract `larkline.exe` from the release zip and put it on `PATH`. Upgrades are checked with `larkline upgrade --check`; install the new binary yourself so a running daemon keeps its old inode until restart. See the [installation guide](https://luozhouyang.com/en/larkline/getting-started/installation/) for assets, checksums, upgrades, and uninstall.

## Quick start

### 1. Create a profile

```bash
larkline onboard
```

Scan the terminal QR code with Feishu / Lark and confirm the app. The profile is written to `~/.larkline/config.json` with the default name `bot` (then `bot-2`, …). Common options: `--name`, `--agent`, `--tenant lark`, `--no-use`.

Already have a PersonalAgent app?

```bash
larkline profile create claude --app-id cli_xxx
```

The command prompts for the App Secret without echoing it. You do not need to choose a project directory up front; switch later with `/cd` or `/session project`.

### 2. Check the setup

```bash
larkline doctor
```

Checks config, credentials, keystore decryption, profiles, each enabled agent binary and transport, the SQLite runtime, process registry, and (as a warning) `lark-cli`. ACP providers (OpenCode, Oh My Pi, presets and custom providers) are verified with a real ACP `initialize` handshake (bounded by `probe.timeoutMs`, default 5s). Provider login is not probed; for OpenCode run `opencode auth login` in a terminal.

### Custom ACP providers

Any ACP-compatible agent can be defined in `config.json` without changing larkline. Custom providers use the `acp_stdio` transport, default to `AGENTS.md` for `/init`, and get history discovery from ACP `session/list` when the agent advertises it.

```jsonc
{
  "agents": {
    "providers": {
      "my-acp": {
        "enabled": true,
        "displayName": "My ACP Agent",
        "binary": "/usr/local/bin/my-acp",
        "args": ["--acp"],
        "envAllowlist": ["MY_ACP_API_KEY"],
        "envPrefixAllowlist": ["MY_ACP_"],
        "env": { "MY_ACP_TELEMETRY": "0" },
        "probe": { "versionArgs": ["--version"], "timeoutMs": 5000 },
        "capabilityOverrides": { "sessionResume": true, "thinking": "supported" }
      }
    }
  }
}
```

Binary resolution order: `agents.binaries.<id>` → `agents.providers.<id>.binary` → `<ID>_BIN` (uppercase id, non-alphanumerics become `_`, e.g. `MY_ACP_BIN`) → catalog default → provider id. Native (non-ACP) providers require a compiled adapter; configuring a non-`acp_stdio` transport for a custom provider is reported by `larkline doctor` and rejected at runtime. Unknown provider ids are loaded tolerantly, preserved on save, and flagged by `larkline doctor`.

### 3. Run in the foreground

```bash
larkline run
```

Prints the profile, app, tenant, agent, workspace, reply mode, and concurrency cap, then connects the Feishu / Lark long connection. Send a DM or `@bot` in a group. Press `Ctrl-C` to stop. `larkline run --dry-run` validates without connecting or starting an agent; `--agent` and `--cwd` override defaults for that run.

### 4. Install the service

Stop the foreground process first, then install and start the per-profile daemon:

```bash
larkline start
larkline status
```

`start` installs or updates the OS service, stops a live instance, and starts the new one:

- macOS: launchd user agent `ai.larkline.bot.<profile>`
- Linux: systemd user unit `larkline.bot.<profile>.service`
- Windows: Task Scheduler task `Larkline.Bot.<profile>`

Do not run `larkline run` and the daemon against the same app and profile at once. Daemon logs live under `~/.larkline/profiles/<profile>/logs/daemon/`.

### 5. Talk to the bot

```text
/status
/help
```

Start with `/status`: it shows the profile, app, tenant, effective agent/model/effort, working directory, reply mode, runtime state, and live run scopes.

## Common commands

| Chat command | What it does |
|---|---|
| `/new [options]` | Create a group-chat session (optional `--project`, `--agent`, `--model`, `--effort`) |
| `/session [show\|project\|agent\|model\|effort]` | Show or change the current session's settings |
| `/clear`, `/reset` | Interrupt the run and clear context while keeping settings |
| `/cd <path>`, `/pwd`, `/ws` | Switch and inspect working directories and project aliases |
| `/resume [use <session-id>]`, `/sessions`, `/continue`, `/rename`, `/delete` | List/search/continue sessions, set titles, or clear local bindings |
| `/status`, `/agent`, `/providers`, `/agents`, `/doctor` | Inspect runtime/options; switch provider; inspect providers and sub-agents |
| `/permissions`, `/approvals`, `/plan`, `/commands`, `/native` | Scope permissions, provider modes, plan mode, and provider-advertised commands |
| `/mcp`, `/skills`, `/memory` | Read-only provider-scoped MCP, skills, and instruction files |
| `/export`, `/commit`, `/review` | Export durable sessions (md/json/html), commit staged changes, review diffs/PRs |
| `/stop` | Abort the current run (same as the card's stop button) |
| `/task` (`/tasks`), `/diff`, `/project` | Subtasks/worktrees, Git changes, and project context |
| `/test`, `/build`, `/lint` | Run local project checks with live card output |
| `/pr`, `/ci` | Create/view a PR and inspect PR checks with `gh` |
| `/meeting`, `/help` | Meeting agent commands and the full command list |

CLI highlights:

```bash
larkline run [--dry-run] [--agent <provider>] [--cwd <path>]
larkline doctor
larkline onboard [--name <name>] [--agent <provider>] [--tenant feishu|lark]
larkline profile list|create|use|remove|show
larkline start|stop|restart|status|unregister
larkline secrets get|set|list|remove
larkline task --prompt "<goal>" [--worktree] [--max-tasks <n>]
larkline db verify|repair|cleanup|outbox|interactions|turns
larkline ps|kill|upgrade
```

Full command and configuration references are in the [English docs](https://luozhouyang.com/en/larkline/).

## Configuration at a glance

Profiles live in `~/.larkline/config.json` (`activeProfile` + `profiles`). A profile holds the app id, tenant, default agent/preferences, enabled providers, access lists, and workspace; App Secrets are stored separately in the encrypted keystore (`secrets.enc`), and the config only keeps a reference.

Key paths under `~/.larkline/profiles/<profile>/`:

| Path | Content |
|---|---|
| `runtime.sqlite3` | Turns, events, interactions, outbox, agent sessions, idempotency records |
| `sessions.json` | Resumable session per scope/agent and timeout overrides |
| `scope-settings.json` | Per-scope project, agent, model, and effort |
| `pending.json` | Durable per-scope message queue (24-hour per-message TTL) |
| `projects.json` | Named project aliases for `/ws` |
| `secrets.enc`, `.keystore.salt` | Encrypted App Secret and key derivation salt |
| `logs/daemon/` | Daemon stdout/stderr logs |

Environment variables: `LARKLINE_HOME` (state root), `LARKLINE_PROFILE` (active profile), and `<PROVIDER>_BIN` (`CLAUDE_BIN`, `CODEX_BIN`, `OPENCODE_BIN`, `PI_BIN`, `OMP_BIN`) as binary overrides below `agents.binaries`.

## Development

```bash
cargo build --release
cargo fmt --all -- --check
cargo clippy --workspace --all-targets
cargo test --workspace
./target/release/larkline doctor
```

Validate real provider CLIs and the command surface against a local OpenAI-compatible proxy (installs missing preset CLIs, creates isolated temp configs, runs ACP handshakes, real turns, and the command probe):

```bash
bash scripts/real-agent-check.sh --help
bash scripts/real-agent-check.sh
```

Rust 1.88 or newer is required. CI runs tests on macOS, Ubuntu, and Windows; formatting and clippy run on Linux. Releases are tag-driven (`v*`): build static musl Linux x86_64/aarch64, macOS universal (Developer ID signing/notarization once Apple secrets are configured), and Windows x86_64, then publish assets with `SHA256SUMS`.

## License

[MIT](./LICENSE)

<img src="./assets/larkline-group.jpg" alt="Feedback group QR code" width="360">
