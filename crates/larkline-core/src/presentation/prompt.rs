//! Agent prompt assembly over structured bridge context.

use larkline_kernel::domain::message::PromptAttachment;
use serde::Serialize;

pub use larkline_contract::model::prompt::{PromptContext, PromptMention};

pub fn build_agent_prompt(context: &PromptContext, user_input: &str) -> String {
    build_agent_prompt_with_attachments(context, user_input, &[])
}

pub fn build_agent_prompt_with_attachments(
    context: &PromptContext,
    user_input: &str,
    attachments: &[PromptAttachment],
) -> String {
    let context_json = safe_json(context);
    let input_json = safe_json(&serde_json::json!({ "text": user_input }));
    let mut sections = vec![format!(
        "<bridge_context>\n{context_json}\n</bridge_context>"
    )];
    if !attachments.is_empty() {
        let attachments_json = safe_json(attachments);
        sections.push(format!("<attachments>\n{attachments_json}\n</attachments>"));
    }
    sections.push(format!("<user_input>\n{input_json}\n</user_input>"));
    sections.join("\n\n")
}

fn safe_json<T: Serialize + ?Sized>(value: &T) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "null".to_string())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}
