//! Timeline-driven rendering that preserves the agent's emission order.

use larkline_contract::model::view_model::{
    ConversationView, MessagePart, TimelineEntry, ToolView,
};
use larkline_contract::presentation::{CardRenderOptions, MAX_CARD_TEXT_CHARS};
use serde_json::Value;

use super::elements::{collapsible_panel, markdown, truncate_chars, truncate_section, with_role};
use super::sections::content_block_text;
use super::tool::render_tool;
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
            let mut lines = Vec::with_capacity(tools.len());
            for tool in &tools {
                lines.push(render_tool(tool, compact, locale));
            }
            let count = tools.len().to_string();
            elements.push(collapsible_panel(
                locale.t("card.tool_calls", &[("count", &count)]),
                "code_outlined",
                "blue",
                expanded,
                vec![markdown(lines.join("\n\n"))],
            ));
        }
        TimelineRenderBlock::Text(answers) => {
            let joined = answers.join("\n\n");
            let content = if markdown_mode {
                joined
            } else {
                format!("**{}**\n{joined}", locale.t("card.answer", &[]))
            };
            elements.push(markdown(truncate_chars(&content, MAX_CARD_TEXT_CHARS)));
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

pub(super) fn push_timeline_elements(
    view: &ConversationView,
    options: &CardRenderOptions,
    policy: CardPolicy,
    markdown_mode: bool,
    expanded: bool,
    elements: &mut Vec<Value>,
    last_answer_index: &mut Option<usize>,
) {
    let locale = options.locale;
    let show_thinking = options.show_reasoning && policy.reasoning_limit.is_some();
    let show_tools = options.show_tools && policy.tools_mode != ToolsMode::Hidden;
    let blocks = view.timeline_entries();
    let mut pending: Option<TimelineRenderBlock<'_>> = None;
    for entry in blocks.iter() {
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
                        if matches!(pending.as_ref(), Some(TimelineRenderBlock::Thinking(_))) {
                            if let Some(TimelineRenderBlock::Thinking(texts)) = &mut pending {
                                texts.push(text);
                            }
                        } else {
                            if let Some(block) = pending.take() {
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
                            pending = Some(TimelineRenderBlock::Thinking(vec![text]));
                        }
                    }
                    MessagePart::Text { text } => {
                        if text.trim().is_empty() {
                            continue;
                        }
                        let rendered = with_role(message.role, text, locale);
                        if matches!(pending.as_ref(), Some(TimelineRenderBlock::Text(_))) {
                            if let Some(TimelineRenderBlock::Text(answers)) = &mut pending {
                                answers.push(rendered);
                            }
                        } else {
                            if let Some(block) = pending.take() {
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
                            pending = Some(TimelineRenderBlock::Text(vec![rendered]));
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
                        if matches!(pending.as_ref(), Some(TimelineRenderBlock::Text(_))) {
                            if let Some(TimelineRenderBlock::Text(answers)) = &mut pending {
                                answers.push(rendered);
                            }
                        } else {
                            if let Some(block) = pending.take() {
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
                            pending = Some(TimelineRenderBlock::Text(vec![rendered]));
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
                if matches!(pending.as_ref(), Some(TimelineRenderBlock::Tools(_))) {
                    if let Some(TimelineRenderBlock::Tools(tools)) = &mut pending {
                        tools.push(tool);
                    }
                } else {
                    if let Some(block) = pending.take() {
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
                    pending = Some(TimelineRenderBlock::Tools(vec![tool]));
                }
            }
            TimelineEntry::Notice { notice_index } => {
                let Some(notice) = view.notices.get(*notice_index) else {
                    continue;
                };
                if matches!(pending.as_ref(), Some(TimelineRenderBlock::Notices(_))) {
                    if let Some(TimelineRenderBlock::Notices(notices)) = &mut pending {
                        notices.push(notice.as_str());
                    }
                } else {
                    if let Some(block) = pending.take() {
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
                    pending = Some(TimelineRenderBlock::Notices(vec![notice.as_str()]));
                }
            }
        }
    }
    if let Some(block) = pending.take() {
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
