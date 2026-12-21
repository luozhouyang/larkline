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

use serde_json::Value;

/// An adapter-rendered card payload (CardKit JSON). Core services pass these
/// opaque values to the platform port; validation and wire-specific concerns
/// stay in the adapter.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderedCard(Value);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid card: {0}")]
pub struct CardValidationError(pub String);

impl RenderedCard {
    /// Wrap a rendered card value with lightweight structural validation so
    /// malformed renderer output is rejected before reaching the platform.
    pub fn from_value(value: Value) -> Result<Self, CardValidationError> {
        let Some(object) = value.as_object() else {
            return Err(CardValidationError(
                "card must be a JSON object".to_string(),
            ));
        };
        if object.get("schema").and_then(Value::as_str) != Some("2.0") {
            return Err(CardValidationError(
                "card schema must be \"2.0\"".to_string(),
            ));
        }
        let Some(body) = object.get("body").and_then(Value::as_object) else {
            return Err(CardValidationError(
                "card body must be a JSON object".to_string(),
            ));
        };
        if body.get("elements").and_then(Value::as_array).is_none() {
            return Err(CardValidationError(
                "card body.elements must be a JSON array".to_string(),
            ));
        }
        Ok(Self(value))
    }

    pub fn as_value(&self) -> &Value {
        &self.0
    }

    pub fn into_value(self) -> Value {
        self.0
    }
}

impl Serialize for RenderedCard {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RenderedCard {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Self::from_value(value).map_err(serde::de::Error::custom)
    }
}
