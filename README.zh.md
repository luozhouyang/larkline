<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/larkline-logo-dark.png">
    <img src="assets/larkline-logo-light.png" alt="Larkline 标志 — 一只被牵引线牵着的小云雀" width="520">
  </picture>
</p>

# larkline

larkline 是一个单个静态 Rust 二进制，用来把飞书 / Lark 聊天和本机编程 agent 打通。启动 bridge，扫码绑定 PersonalAgent 应用，就可以在私聊、群聊、话题或云文档评论里与 Claude Code、Codex、OpenCode、Pi Coding Agent、Oh My Pi，或内置/自定义 ACP agent 对话。larkline 只负责启动本机已有的 CLI，不内置模型运行时，也不需要 Node.js 或 npm。

[完整中文文档](https://luozhouyang.com/larkline/) · [English documentation](https://luozhouyang.com/en/larkline/) · [English README](./README.md) · [产品说明](https://larkcommunity.feishu.cn/docx/OaRIdFIRFoLM3xxTmKwcetHqn5e)

![larkline 架构：飞书 / Lark、bridge、本机 agent 和工作目录](https://luozhouyang.com/larkline/images/architecture.png)

*bridge 是唯一长期运行的进程；agent 是本机子进程，持久状态保存在 `~/.larkline`。*

## 核心特性

- **统一驱动模型，内置与自定义 agent 皆可。** Claude Code、Codex、OpenCode（ACP）、Pi Coding Agent（JSONL RPC）、Oh My Pi（ACP）以及七个内置 ACP 预设（Antigravity CLI、GitHub Copilot CLI、Qwen Code、Cursor CLI、Kimi Code CLI、Kiro CLI、Goose）共享同一套事件与交互管线；所有内置 agent 和新添加的自定义 provider 默认启用。其它 ACP agent 可直接在 `config.json` 的 `agents.providers.<id>` 中定义，无需重编译。可以按需禁用，也可以按会话切换。
- **会话即群聊。** `/new` 创建新的群聊并绑定会话，独立保存项目/工作目录、agent、模型和思考强度；`/session` 查看或修改设置，`/cd`、`/pwd`、`/ws` 管理目录和项目别名。
- **流式卡片与长任务接续。** 答案和紧凑工具摘要持续更新在同一张卡片上，运行中的卡片带停止按钮。飞书约 10 分钟后会停止接受流式卡片更新，larkline 在约 8.5 分钟时自动接续到新卡片。过长的最终回答会拆成连续的后续卡片，而不是被截断。
- **授权与提问卡片。** Agent 权限请求、Claude/Codex/Pi 工具审批、用户选择题和 ACP 表单都会变成带按钮或输入框的飞书卡片。只有本轮发起人可以操作；超时或失败会 fail-closed 拒绝/取消。
- **持久化运行时与恢复。** Turn、事件、交互、会话和 outbox 持久化到 `runtime.sqlite3`。启动恢复处理中断和未知结果，不自动重放 prompt；outbox 重试最终回复；`larkline db` 提供校验、清理、outbox、交互和未知 turn 运维命令。
- **任务编排与开发工作流。** `/task` 把目标拆成子任务并通过同一套 runtime 执行，可选独立 Git worktree 隔离及应用/丢弃结果。`/diff`、`/project`、`/test`、`/build`、`/lint`、`/pr`、`/ci` 可以在聊天里操作当前项目。
- **云文档评论与会议。** 在支持的文档评论（`doc`、`docx`、`sheet`、`file`）里 `@bot`；可选的会议智能体可以入会、回答问题并基于实时字幕生成纪要。
- **多 profile 与系统服务。** 一台机器可以维护多个 profile，支持 launchd、systemd 和 Task Scheduler。App Secret 存在本地加密 keystore 中，不会明文写进 `config.json`。

## 前置条件

- macOS、Linux 或 Windows。
- 本机安装并登录至少一个编程 agent：
  - Claude Code：`claude`
  - Codex CLI：`codex`
  - OpenCode：`opencode`，必须支持 ACP（`opencode acp --help`）；在终端执行 `opencode auth login` 登录 provider
  - Pi Coding Agent：`pi`
  - Oh My Pi：`omp`
- 内置 ACP 预设（默认启用；可通过 `agents.providers.<id>.enabled: false` 禁用某个 provider，或在 `agents.enabled` 中只保留子集）：
  - Antigravity CLI：`agy`（`--process-per-session`）
  - GitHub Copilot CLI：`copilot`
  - Qwen Code：`qwen`
  - Cursor CLI：`cursor-agent`
  - Kimi Code CLI：`kimi`
  - Kiro CLI：`kiro-cli`
  - Goose：`goose`
- 一个飞书 / Lark **PersonalAgent** 应用。`larkline onboard` 可以通过扫码创建并绑定。
- 运行 bridge 的机器能访问飞书 / Lark 网络。

每个 agent CLI 仍遵循自己的安装要求；larkline 只启动本机已有的二进制。

## 安装

```bash
curl -fsSL https://raw.githubusercontent.com/luozhouyang/larkline/main/install.sh -o /tmp/larkline-install.sh
sh /tmp/larkline-install.sh
```

安装脚本会下载对应平台的 release 产物，在提供 `SHA256SUMS` 时校验，默认安装到 `~/.local/bin`（不需要 `sudo`）。先把脚本保存到文件再执行，方便检查内容。

固定版本或指定目录：

```bash
sh /tmp/larkline-install.sh --version <version>
sh /tmp/larkline-install.sh --dir "$HOME/bin"
```

Release 产物覆盖 macOS universal、Linux x86_64/aarch64（静态 musl）和 Windows x86_64。Windows 上从 release zip 解压 `larkline.exe` 并放进 `PATH`。升级前用 `larkline upgrade --check` 查询版本；请手动替换二进制并重启服务，运行中的 daemon 会继续使用旧 inode 完成当前工作。完整平台产物、校验、升级和卸载说明见[安装文档](https://luozhouyang.com/larkline/getting-started/installation/)。

## 快速开始

### 1. 创建 profile

```bash
larkline onboard
```

终端会显示二维码，用飞书 / Lark 扫码并确认应用。profile 写入 `~/.larkline/config.json`，默认名 `bot`（之后是 `bot-2`……）。常用参数：`--name`、`--agent`、`--tenant lark`、`--no-use`。

如果已经有 PersonalAgent 应用：

```bash
larkline profile create claude --app-id cli_xxx
```

命令会无回显提示输入 App Secret。不需要提前指定项目目录，之后可以在聊天里用 `/cd` 或 `/session project` 切换。

### 2. 检查配置

```bash
larkline doctor
```

检查配置、凭据、keystore 解密、profile、已启用 agent 的二进制和传输方式、SQLite 运行时、进程注册表，并将 `lark-cli` 作为警告项检查。ACP provider（OpenCode、Oh My Pi、内置预设与自定义 provider）会执行真实的 ACP `initialize` 握手（受 `probe.timeoutMs` 限制，默认 5 秒）。它不检查 provider 登录状态；OpenCode 请在终端运行 `opencode auth login`。

### 自定义 ACP Provider

任何 ACP 兼容 agent 都可以直接在 `config.json` 中定义，无需重新编译 larkline。自定义 provider 固定使用 `acp_stdio` 传输，`/init` 默认写入 `AGENTS.md`；当 agent 声明 `session/list` 能力时，`/resume` 会自动通过 ACP `session/list` 发现历史会话。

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

二进制解析优先级：`agents.binaries.<id>` → `agents.providers.<id>.binary` → `<ID>_BIN`（id 大写，非字母数字替换为 `_`，如 `MY_ACP_BIN`）→ catalog 默认值 → provider id。原生（非 ACP）agent 需要编译期适配器；自定义 provider 配置非 `acp_stdio` 传输时，`larkline doctor` 会报告并在运行时拒绝。未知 provider id 采用宽容加载，保存时保留，并由 `larkline doctor` 警告。

### 3. 前台运行

```bash
larkline run
```

打印 profile、app、tenant、agent、工作目录、回复模式和并发上限，然后连接飞书 / Lark 长连接。私聊 bot，或在群里 `@bot`。按 `Ctrl-C` 停止。`larkline run --dry-run` 只校验不连接、不启动 agent；`--agent` 和 `--cwd` 可以覆盖本次运行默认值。

### 4. 安装系统服务

先停掉前台进程，再安装并启动按 profile 隔离的 daemon：

```bash
larkline start
larkline status
```

`start` 会在需要时安装或更新系统服务，停止旧实例，再启动新实例：

- macOS：launchd 用户代理 `ai.larkline.bot.<profile>`
- Linux：systemd 用户单元 `larkline.bot.<profile>.service`
- Windows：Task Scheduler 任务 `Larkline.Bot.<profile>`

不要在同一个应用和 profile 上同时运行 `larkline run` 和系统服务。daemon 日志在 `~/.larkline/profiles/<profile>/logs/daemon/`。

### 5. 开始对话

```text
/status
/help
```

先发 `/status`：它会显示 profile、app、tenant、生效的 agent/模型/思考强度、工作目录、回复模式、运行时状态和当前活跃 scope。

## 常用命令

| 聊天命令 | 作用 |
|---|---|
| `/new [选项]` | 创建群聊会话（可选 `--project`、`--agent`、`--model`、`--effort`） |
| `/session [show\|project\|agent\|model\|effort]` | 查看或修改当前会话设置 |
| `/clear`、`/reset` | 中断任务并清空上下文，保留设置 |
| `/cd <路径>`、`/pwd`、`/ws` | 切换/查看工作目录与项目别名 |
| `/resume [use <session-id>]`、`/sessions`、`/continue`、`/rename`、`/delete` | 列出/搜索/继续会话，设置标题或清理本地绑定 |
| `/status`、`/agent`、`/providers`、`/agents`、`/doctor` | 查看运行时与选项、切换 provider、查看 provider 与子 Agent |
| `/permissions`、`/approvals`、`/plan`、`/commands`、`/native` | scope 权限、provider 模式、plan 模式与 provider 广告命令 |
| `/mcp`、`/skills`、`/memory` | 按当前 provider 只读查看 MCP、技能和指令文件 |
| `/export`、`/commit`、`/review` | 导出 durable 会话（md/json/html）、提交暂存区、审查 diff/PR |
| `/stop` | 中断当前任务（等同卡片上的停止按钮） |
| `/task`（`/tasks`）、`/diff`、`/project` | 子任务/worktree、Git 变更和项目上下文 |
| `/test`、`/build`、`/lint` | 在当前项目运行本地检查并流式展示输出 |
| `/pr`、`/ci` | 使用 `gh` 创建/查看 PR 和检查状态 |
| `/meeting`、`/help` | 会议智能体命令和完整命令列表 |

常用 CLI：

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

完整命令和配置参考见[中文文档](https://luozhouyang.com/larkline/)。

## 配置与数据目录

Profile 保存在 `~/.larkline/config.json`（`activeProfile` 和 `profiles`）。每个 profile 保存 app id、tenant、默认 agent/偏好、启用的 provider、访问名单和工作目录；App Secret 单独保存在加密 keystore（`secrets.enc`）中，配置里只保留引用。

`~/.larkline/profiles/<profile>/` 下的关键路径：

| 路径 | 内容 |
|---|---|
| `runtime.sqlite3` | Turn、事件、交互、outbox、agent 会话和幂等记录 |
| `sessions.json` | 每个 scope/agent 的可恢复会话和超时覆盖 |
| `scope-settings.json` | 按 scope 保存的项目、agent、模型和思考强度 |
| `pending.json` | 持久化按 scope 排队消息（逐消息 24 小时 TTL） |
| `projects.json` | `/ws` 管理的命名项目别名 |
| `secrets.enc`、`.keystore.salt` | 加密 App Secret 与派生 salt |
| `logs/daemon/` | daemon 的 stdout/stderr 日志 |

环境变量：`LARKLINE_HOME`（状态根目录）、`LARKLINE_PROFILE`（当前 profile），以及 `<PROVIDER>_BIN`（`CLAUDE_BIN`、`CODEX_BIN`、`OPENCODE_BIN`、`PI_BIN`、`OMP_BIN`）作为 `agents.binaries` 之下的二进制覆盖。

## 开发

```bash
cargo build --release
cargo fmt --all -- --check
cargo clippy --workspace --all-targets
cargo test --workspace
./target/release/larkline doctor
```

使用本地 OpenAI 兼容 proxy 验证真实 provider CLI 与命令面（缺失的预设 CLI 会自动安装，配置写到临时目录，依次执行 ACP 握手、真实对话和命令探测）：

```bash
bash scripts/real-agent-check.sh --help
bash scripts/real-agent-check.sh
```

需要 Rust 1.88 或更新版本。CI 在 macOS、Ubuntu 和 Windows 上运行测试；格式检查和 clippy 在 Linux 上运行。发布由 `v*` tag 触发：构建静态 musl 的 Linux x86_64/aarch64、macOS Universal（配置 Apple secrets 后执行 Developer ID 签名和 notarize）以及 Windows x86_64，并上传带 `SHA256SUMS` 的产物。

## 许可

[MIT](./LICENSE)

<img src="./assets/larkline-group.jpg" alt="飞书反馈群二维码" width="360">
