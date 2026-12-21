//! Platform-agnostic card and form presentation models.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeCard {
    pub title: String,
    pub body: String,
    pub footer: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunCardView {
    pub title: String,
    pub status: String,
    pub body: String,
    pub footer: Option<String>,
    pub can_stop: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardButton {
    pub label: String,
    pub action: String,
    pub style: Option<String>,
    pub disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormFieldSpec {
    pub name: String,
    pub label: String,
    pub required: bool,
    pub input_kind: String,
    pub options: Vec<String>,
    pub default_value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardForm {
    pub fields: Vec<FormFieldSpec>,
    pub submit_label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CardBlock {
    Text(String),
    Markdown(String),
    Button(CardButton),
    Form(CardForm),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CardSpec {
    Notice(NoticeCard),
    Run(RunCardView),
    Approval {
        title: String,
        preview: String,
        buttons: Vec<CardButton>,
    },
    Question {
        title: String,
        blocks: Vec<CardBlock>,
    },
    Wizard {
        title: String,
        blocks: Vec<CardBlock>,
    },
    AcpPermission {
        title: String,
        preview: String,
        buttons: Vec<CardButton>,
    },
    AcpElicitation {
        title: String,
        message: String,
        form: CardForm,
    },
    Config(NoticeCard),
    Custom {
        title: String,
        blocks: Vec<CardBlock>,
    },
}
