//! Timeline-driven rendering that preserves the agent's emission order.

use larkline_contract::model::view_model::{
    ConversationView, MessagePart, TimelineEntry, ToolView, ToolViewStatus,
};
use larkline_contract::presentation::CardRenderOptions;
use larkline_i18n::Localizer;
use serde_json::Value;

use super::elements::{collapsible_panel, markdown, truncate_section, with_role};
use super::sections::content_block_text;
use super::tool::render_tool_panel;
use super::{CardPolicy, ToolsMode};

enum TimelineRenderBlock<'a> {
    Thinking(Vec<&'a str>),
    Tools(Vec<&'a ToolView>),
    Text(Vec<String>),
    Notices(Vec<&'a str>),
}

fn flush_timeline_block(
    block: TimelineRenderBlock<'_>,
    options: &CardRenderOptions,
    policy: CardPolicy,
    markdown_mode: bool,
    expanded: bool,
    elements: &mut Vec<Value>,
    last_answer_index: &mut Option<usize>,
) {
    let locale = options.locale;
    match block {
        TimelineRenderBlock::Thinking(texts) => {
            let Some(limit) = policy.reasoning_limit else {
                return;
            };
            let joined = texts.join("\n\n");
            if joined.is_empty() {
                return;
            }
            elements.push(collapsible_panel(
                locale.t("card.thinking", &[]),
                "details_outlined",
                "purple",
                expanded,
                vec![markdown(truncate_section(&joined, limit, locale))],
            ));
        }
        TimelineRenderBlock::Tools(tools) => {
            let compact = policy.tools_mode == ToolsMode::Compact;
            let mut tool_elements = Vec::with_capacity(tools.len());
            for tool in &tools {
                let running = tool.status == ToolViewStatus::Running;
                // Only the running tool streams open; finished tools stay
                // folded inside the shared tool-calls section.
                tool_elements.push(render_tool_panel(
                    tool,
                    compact,
                    expanded && running,
                    locale,
                ));
            }
            let count = tools.len().to_string();
            elements.push(collapsible_panel(
                locale.t("card.tool_calls", &[("count", &count)]),
                "code_outlined",
                "blue",
                expanded,
                tool_elements,
            ));
        }
        TimelineRenderBlock::Text(answers) => {
            let joined = answers.join("\n\n");
            let content = if markdown_mode {
                joined
            } else {
                format!("**{}**\n{joined}", locale.t("card.answer", &[]))
            };
            elements.push(markdown(content));
            *last_answer_index = Some(elements.len() - 1);
        }
        TimelineRenderBlock::Notices(notices) => {
            let mut lines = vec![locale.t("lark.section.notices", &[])];
            for notice in notices {
                lines.push(format!("- {notice}"));
            }
            elements.push(markdown(lines.join("\n")));
        }
    }
}

fn collect_timeline_blocks<'a>(
    view: &'a ConversationView,
    show_thinking: bool,
    show_tools: bool,
    locale: Localizer,
) -> Vec<TimelineRenderBlock<'a>> {
    let mut blocks: Vec<TimelineRenderBlock<'a>> = Vec::new();
    for entry in view.timeline_entries().iter() {
        match entry {
            TimelineEntry::MessagePart {
                message_index,
                part_index,
            } => {
                let Some(message) = view.messages.get(*message_index) else {
                    continue;
                };
                let Some(part) = message.parts.get(*part_index) else {
                    continue;
                };
                match part {
                    MessagePart::Thinking { text } if show_thinking => {
                        let text = text.trim();
                        if text.is_empty() {
                            continue;
                        }
                        if let Some(TimelineRenderBlock::Thinking(texts)) = blocks.last_mut() {
                            texts.push(text);
                        } else {
                            blocks.push(TimelineRenderBlock::Thinking(vec![text]));
                        }
                    }
                    MessagePart::Text { text } => {
                        if text.trim().is_empty() {
                            continue;
                        }
                        let rendered = with_role(message.role, text, locale);
                        if let Some(TimelineRenderBlock::Text(answers)) = blocks.last_mut() {
                            answers.push(rendered);
                        } else {
                            blocks.push(TimelineRenderBlock::Text(vec![rendered]));
                        }
                    }
                    MessagePart::Content { block } => {
                        let Some(rendered) = content_block_text(block, locale) else {
                            continue;
                        };
                        if rendered.trim().is_empty() {
                            continue;
                        }
                        let rendered = with_role(message.role, &rendered, locale);
                        if let Some(TimelineRenderBlock::Text(answers)) = blocks.last_mut() {
                            answers.push(rendered);
                        } else {
                            blocks.push(TimelineRenderBlock::Text(vec![rendered]));
                        }
                    }
                    _ => {}
                }
            }
            TimelineEntry::Tool { tool_call_id } => {
                if !show_tools {
                    continue;
                }
                let Some(tool) = view.tools.iter().find(|tool| tool.id == *tool_call_id) else {
                    continue;
                };
                if let Some(TimelineRenderBlock::Tools(tools)) = blocks.last_mut() {
                    tools.push(tool);
                } else {
                    blocks.push(TimelineRenderBlock::Tools(vec![tool]));
                }
            }
            TimelineEntry::Notice { notice_index } => {
                let Some(notice) = view.notices.get(*notice_index) else {
                    continue;
                };
                if let Some(TimelineRenderBlock::Notices(notices)) = blocks.last_mut() {
                    notices.push(notice.as_str());
                } else {
                    blocks.push(TimelineRenderBlock::Notices(vec![notice.as_str()]));
                }
            }
        }
    }
    blocks
}

pub(super) fn push_timeline_elements(
    view: &ConversationView,
    options: &CardRenderOptions,
    policy: CardPolicy,
    markdown_mode: bool,
    elements: &mut Vec<Value>,
    last_answer_index: &mut Option<usize>,
) {
    let locale = options.locale;
    let show_thinking = options.show_reasoning && policy.reasoning_limit.is_some();
    let show_tools = options.show_tools && policy.tools_mode != ToolsMode::Hidden;
    let blocks = collect_timeline_blocks(view, show_thinking, show_tools, locale);
    let active = view.status.is_active();
    let last = blocks.len().saturating_sub(1);
    for (index, block) in blocks.into_iter().enumerate() {
        // Every panel owns its collapsed state. While streaming, only the
        // section currently producing content stays open: the latest thinking
        // block, or a tool-calls block with a running tool. Older sections
        // collapse automatically as the run grows, and the terminal frame
        // collapses everything.
        let expanded = active
            && match &block {
                TimelineRenderBlock::Thinking(_) => index == last,
                TimelineRenderBlock::Tools(tools) => tools
                    .iter()
                    .any(|tool| tool.status == ToolViewStatus::Running),
                TimelineRenderBlock::Text(_) | TimelineRenderBlock::Notices(_) => false,
            };
        flush_timeline_block(
            block,
            options,
            policy,
            markdown_mode,
            expanded,
            elements,
            last_answer_index,
        );
    }
}
