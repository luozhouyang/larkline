use larkline_contract::model::prompt::PromptMention;
use larkline_contract::ports::media::{
    MediaAttachmentKind as AttachmentKind, MediaDecision as AttachmentDecision,
    NormalizedAttachment,
};
use larkline_kernel::domain::message::{InboundMessage, MessageSenderType};
use std::collections::HashSet;

/// Join a batch's text into the `<user_input>` body.
/// Mirrors the TS `buildPrompt`: single-message batches stay verbatim; merged
/// batches prefix each non-empty segment with `[sender]:` so the agent can tell
/// who said what, and segments are separated by a blank line. A batch whose
/// messages carry only attachments gets the TS "请看下面的附件。" fallback.
pub(crate) fn batch_user_input(batch: &[InboundMessage], has_attachments: bool) -> String {
    let annotate = batch.len() > 1;
    let texts: Vec<String> = batch
        .iter()
        .filter_map(|message| {
            let text = message.text.trim();
            if text.is_empty() {
                return None;
            }
            Some(if annotate {
                format!("{} {text}", sender_annotation(message))
            } else {
                text.to_string()
            })
        })
        .collect();

    if !texts.is_empty() {
        texts.join("\n\n")
    } else if has_attachments {
        "请看下面的附件。".to_string()
    } else {
        // Also the TS fallback; the bridge drops empty-text messages at intake,
        // so this mainly keeps the helper total.
        "（对方发来一条没有正文的消息——通常是只 @ 了你的唤醒（ping）。请简短回应。）".to_string()
    }
}

/// Image paths forwarded to Codex via `--image`.
///
/// TS (`run-flow.ts`) filters the policy attachments to accepted images and
/// passes them only to Codex; Claude receives the paths in the prompt text
/// instead. Skipped/rejected images never reach argv.
pub(crate) fn accepted_image_paths(attachments: &[NormalizedAttachment]) -> Vec<String> {
    attachments
        .iter()
        .filter(|attachment| {
            attachment.kind == AttachmentKind::Image
                && attachment.decision == AttachmentDecision::Accepted
        })
        .map(|attachment| attachment.path.to_string_lossy().into_owned())
        .collect()
}

/// `[name (type)]:` prefix used when a batch merges several senders.
///
/// The Rust `InboundMessage` has no `senderName`, so the sender open id is
/// the stable label.
pub(crate) fn sender_annotation(message: &InboundMessage) -> String {
    let name = message.sender_id.as_str();
    match message.sender.sender_type {
        MessageSenderType::User => format!("[{name} (user)]:"),
        MessageSenderType::Bot => format!("[{name} (bot)]:"),
        MessageSenderType::Unknown => format!("[{name}]:"),
    }
}

/// Merge mentions from every message in the batch, deduplicating like the TS
/// `mergeMentions` (by `open_id`, else by `name:key`).
pub(crate) fn merge_mentions(batch: &[InboundMessage]) -> Vec<PromptMention> {
    let mut seen = HashSet::new();
    let mut mentions = Vec::new();
    for message in batch {
        for mention in &message.mentions {
            let key = if mention.open_id.is_empty() {
                format!(
                    "{}:{}",
                    mention.name.as_deref().unwrap_or_default(),
                    mention.key
                )
            } else {
                mention.open_id.clone()
            };
            if !seen.insert(key) {
                continue;
            }
            mentions.push(PromptMention {
                open_id: Some(mention.open_id.clone()).filter(|id| !id.is_empty()),
                name: mention.name.clone(),
                is_bot: Some(mention.mentioned_type == MessageSenderType::Bot),
            });
        }
    }
    mentions
}
