//! Platform-agnostic card and form presentation models.

use serde::{Deserialize, Serialize};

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
