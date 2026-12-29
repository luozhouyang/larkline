//! Data for the rendered `/help` command card.
//!
//! Keeping the command catalog as structured entries lets the platform
//! renderer show compact collapsible sections instead of a single long text
//! wall, while the plain-text fallback stays short.

use larkline_i18n::{DisplayLocale, translate_text};

use larkline_contract::presentation::cards::{HelpCardEntry, HelpCardInput, HelpCardSection};

fn entry(command: &str, usage: &str, description: &str) -> HelpCardEntry {
    HelpCardEntry {
        command: command.to_string(),
        usage: usage.to_string(),
        description: description.to_string(),
    }
}

/// Structured command reference used by `/help`.
pub(crate) fn help_card_input(locale: DisplayLocale) -> HelpCardInput {
    let mut input = HelpCardInput {
        title: "Larkline 命令帮助".to_string(),
        subtitle: "点击分类展开或收起。群聊中请使用 `@机器人 /命令`；管理类命令需要管理员权限。"
            .to_string(),
        sections: vec![
            HelpCardSection {
                title: "常用".to_string(),
                icon: "🚀".to_string(),
                expanded: true,
                entries: vec![
                    entry(
                        "/new",
                        "[群名] [--project <名称|路径>] [--agent <provider>] [--model <模型>] [--effort <强度>]",
                        "新建会话；无参数打开创建向导",
                    ),
                    entry("/clear", "[/reset]", "中断当前任务并清空上下文（保留会话设置）"),
                    entry(
                        "/session",
                        "[show|project <名称|路径>|agent <provider>|model <模型|default>|effort <强度|default>]",
                        "查看或修改当前会话设置",
                    ),
                    entry("/resume", "[use <session-id>|search <文本>]", "查看并恢复历史会话"),
                    entry("/status", "", "查看当前项目、Agent、目录和运行状态"),
                    entry("/stop", "[<scope>]", "中断当前任务"),
                    entry("/model", "[模型|default]", "查看或设置当前会话模型"),
                    entry("/effort", "[强度|default]", "查看或设置当前会话思考强度"),
                    entry("/context", "", "查看上下文用量与会话信息"),
                    entry("/usage", "", "查看最近一次运行的 token 用量"),
                    entry("/compact", "[说明]", "压缩当前会话上下文（provider 支持时）"),
                    entry("/plan", "[show|on|off]", "切换只读规划模式"),
                ],
            },
            HelpCardSection {
                title: "会话与目录".to_string(),
                icon: "📁".to_string(),
                expanded: false,
                entries: vec![
                    entry("/new chat", "[群名]", "兼容旧别名；等价于 `/new`"),
                    entry("/cd", "<绝对路径|~/子路径>", "切换工作目录（会重置 session）"),
                    entry("/pwd", "", "显示当前工作目录"),
                    entry("/ws", "[list|save <name>|use <name>|remove <name>]", "命名工作目录/项目别名（`/work` 同义）"),
                    entry("/timeout", "[<1-120>|off|default]", "设置当前会话探活超时"),
                    entry("/export", "[markdown|json|html]", "导出当前 scope 的会话记录"),
                    entry("/fork", "", "fork 当前 provider 会话并切换绑定（provider 支持时）"),
                    entry("/undo", "", "请求 provider 撤销最近操作（能力可用时）"),
                ],
            },
            HelpCardSection {
                title: "Agent 与任务".to_string(),
                icon: "🤖".to_string(),
                expanded: false,
                entries: vec![
                    entry("/agent", "[list|show|capabilities|use <provider>]", "查看或切换当前会话 Provider"),
                    entry("/task", "[goal <目标>|list|show <id>|cancel <id>|retry <id>]", "后台子任务与多 Agent 编排"),
                    entry("/ps", "", "查看运行中的任务与队列状态"),
                    entry("/agents", "[list|show <provider>]", "查看可用 Agent 与能力"),
                ],
            },
            HelpCardSection {
                title: "代码开发".to_string(),
                icon: "🛠️".to_string(),
                expanded: false,
                entries: vec![
                    entry("/project", "", "查看项目上下文（分支、变更、构建命令）"),
                    entry("/diff", "", "查看当前 Git diff 摘要"),
                    entry("/review", "[--staged]", "创建代码审查任务"),
                    entry("/init", "[confirm|cancel|--force]", "预览并生成项目说明文件"),
                    entry("/test", "", "后台运行项目测试"),
                    entry("/build", "", "后台运行项目构建"),
                    entry("/lint", "", "后台运行项目检查"),
                    entry("/pr", "[create [title]|view]", "GitHub PR 操作"),
                    entry("/ci", "", "查看当前 PR CI 状态"),
                ],
            },
            HelpCardSection {
                title: "配置、集成与管理".to_string(),
                icon: "⚙️".to_string(),
                expanded: false,
                entries: vec![
                    entry("/config", "[set ...]", "查看或修改机器人级回复偏好"),
                    entry("/lang", "[zh|en|reset]", "查看或设置当前会话展示语言"),
                    entry("/permissions", "", "只读查看当前运行权限与审批记录"),
                    entry("/mcp", "", "只读查看发现的 MCP 配置"),
                    entry("/skills", "", "只读查看发现的 skills"),
                    entry("/memory", "", "只读查看项目与全局规则文件"),
                    entry("/doctor", "[echo]", "运行自检"),
                    entry("/account", "", "显示当前应用信息"),
                    entry("/doc", "", "查看云文档评论说明"),
                    entry("/meeting", "", "会议智能体（入会/离会/纪要）"),
                    entry("/exit", "", "查看关闭 bot 的 CLI 指引"),
                    entry("/reconnect", "", "查看重连指引"),
                    entry("/invite", "user|admin|group", "维护访问名单"),
                    entry("/remove", "user|admin|group", "维护访问名单"),
                    entry("/help", "", "显示本帮助卡片"),
                ],
            },
        ],
        notes: vec![
            "OpenCode：需安装支持 `opencode acp --help` 的 OpenCode；provider 登录请在终端执行 `opencode auth login`。模型/思考强度来自当前项目 configOptions。"
                .to_string(),
            "与 larkline 同名的 `/...` 斜杠命令会优先由 larkline 处理；其他 `/` 开头消息会透传给 OpenCode。"
                .to_string(),
        ],
        locale,
    };
    if locale != DisplayLocale::Zh {
        input.title = translate_text(locale, &input.title);
        input.subtitle = translate_text(locale, &input.subtitle);
        for section in &mut input.sections {
            section.title = translate_text(locale, &section.title);
            for entry in &mut section.entries {
                entry.description = translate_text(locale, &entry.description);
                entry.usage = translate_text(locale, &entry.usage);
            }
        }
        for note in &mut input.notes {
            *note = translate_text(locale, note);
        }
    }
    input
}

/// Short text only used when the help card cannot be sent.
pub(crate) const HELP_FALLBACK: &str = "帮助卡片发送失败，请发送 `/help` 重试。";
