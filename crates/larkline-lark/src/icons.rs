//! Feishu CardKit 2.0 standard icon helpers.
//!
//! Every token here comes from the official Feishu icon library; colors use
//! the documented card color enum so light/dark themes stay consistent.

use serde_json::{Value, json};

pub(crate) fn standard_icon(token: &str, color: &str) -> Value {
    let mut icon = json!({
        "tag": "standard_icon",
        "token": token,
    });
    if !color.is_empty() {
        icon["color"] = json!(color);
    }
    icon
}

pub(crate) fn panel_icon(token: &str, color: &str) -> Value {
    let mut icon = standard_icon(token, color);
    icon["size"] = json!("16px 16px");
    icon
}

pub(crate) fn header(title: impl Into<String>, token: &str, color: &str, template: &str) -> Value {
    json!({
        "title": {
            "tag": "plain_text",
            "content": title.into()
        },
        "icon": standard_icon(token, color),
        "template": template,
    })
}

pub(crate) fn help_section_icon_color(token: &str) -> &'static str {
    match token {
        "folder_outlined" => "wathet",
        "robot_outlined" => "violet",
        "code_outlined" => "green",
        "setting_outlined" => "grey",
        _ => "blue",
    }
}
