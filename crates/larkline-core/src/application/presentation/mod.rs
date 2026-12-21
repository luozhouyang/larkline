//! Application presentation helpers: pure labels and card input models.

pub mod cards;
pub mod prompt;

pub use cards::*;
pub use prompt::{
    PromptContext, PromptMention, build_agent_prompt, build_agent_prompt_with_attachments,
};

use crate::domain::presentation::{FooterStatus, RunView, Terminal};
use larkline_kernel::domain::event::UserQuestion;
use larkline_kernel::domain::permission::PermissionOptionKind;

/// Card payload byte cap used by renderers and option defaults.
pub const CARD_MAX_BYTES: usize = 30_000;
/// Sanity cap for one rendered answer block.
pub const MAX_CARD_TEXT_CHARS: usize = 100_000;

pub fn card_summary(view: &RunView) -> &'static str {
    match view.terminal() {
        Terminal::Interrupted => "已中断",
        Terminal::IdleTimeout => "已超时",
        Terminal::Error => "出错",
        Terminal::Done => "已完成",
        Terminal::Running if view.pending_approval.is_some() => "等待授权",
        Terminal::Running => match view.footer_status {
            Some(FooterStatus::ToolRunning) => "正在调用工具",
            Some(FooterStatus::Streaming) => "正在输出",
            Some(FooterStatus::Thinking) | None => "思考中",
        },
    }
}

pub fn card_status(view: &RunView) -> &'static str {
    match view.terminal() {
        Terminal::Interrupted => "已中断",
        Terminal::IdleTimeout => "已超时",
        Terminal::Error => "出错",
        Terminal::Done => "已完成",
        Terminal::Running => "运行中",
    }
}

pub fn footer_status_text(status: FooterStatus) -> &'static str {
    match status {
        FooterStatus::Thinking => "🧠 正在思考",
        FooterStatus::ToolRunning => "🧰 正在调用工具",
        FooterStatus::Streaming => "✍️ 正在输出",
    }
}

/// User-facing label for a permission option kind.
pub fn acp_permission_option_label(kind: PermissionOptionKind, name: &str) -> Option<String> {
    match kind {
        PermissionOptionKind::AllowOnce => Some("允许一次".to_string()),
        PermissionOptionKind::AllowAlways => Some("始终允许".to_string()),
        PermissionOptionKind::RejectOnce => Some("拒绝".to_string()),
        PermissionOptionKind::RejectAlways => Some("始终拒绝".to_string()),
        PermissionOptionKind::Other => {
            let name = name.trim();
            (!name.is_empty()).then(|| name.to_string())
        }
    }
}

/// Convert parsed user questions into per-question card models.
pub fn question_card_questions(
    questions: &[UserQuestion],
    actions: &[Vec<(String, String)>],
) -> Vec<QuestionCardQuestion> {
    questions
        .iter()
        .enumerate()
        .map(|(index, question)| QuestionCardQuestion {
            header: question.header.clone(),
            question: question.question.clone(),
            options: question
                .options
                .iter()
                .enumerate()
                .map(|(option_index, option)| {
                    let (action, token) = actions
                        .get(index)
                        .and_then(|row| row.get(option_index))
                        .cloned()
                        .unwrap_or_default();
                    QuestionOptionButton {
                        label: option.label.clone(),
                        description: option.description.clone(),
                        action,
                        token,
                    }
                })
                .collect(),
            selected: Vec::new(),
            multi_select: question.multi_select,
            locked: false,
        })
        .collect()
}
