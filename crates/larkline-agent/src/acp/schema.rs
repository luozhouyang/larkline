//! Compatibility re-exports for the pure elicitation form schema module now
//! owned by larkline-kernel. The SDK wrapper stays here because the protocol
//! type is an agent adapter concern.

pub use larkline_kernel::domain::elicitation::*;

use crate::acp::protocol::ElicitationSchema;

/// Convenience wrapper for an already-deserialized SDK schema type.
pub fn parse_elicitation_form_sdk(
    schema: &ElicitationSchema,
) -> Result<ElicitationForm, UnsupportedSchema> {
    serde_json::to_value(schema)
        .map_err(|_| UnsupportedSchema::NotObject)
        .and_then(|value| parse_elicitation_schema(&value))
}
