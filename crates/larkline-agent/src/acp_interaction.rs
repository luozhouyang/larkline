//! Compatibility surface for ACP interaction contracts now defined in
//! larkline-kernel/core, plus SDK <-> core adapter conversions.

pub use agent_client_protocol::v1::schema as sdk;

use std::collections::BTreeMap;

use agent_client_protocol::v1::schema::{
    CreateElicitationRequest, ElicitationAcceptAction, ElicitationAction,
    ElicitationContentValue as SdkElicitationContentValue, ElicitationMode, ElicitationScope,
    PermissionOptionKind as SdkPermissionOptionKind, RequestPermissionOutcome,
    RequestPermissionRequest, SelectedPermissionOutcome, ToolCallContent as SdkToolCallContent,
    ToolCallUpdate as SdkToolCallUpdate, ToolKind as SdkToolKind,
};

pub use larkline_core::application::interactions::{
    classify_tool_call, outcome_for_decision, permission_preview, select_permission_decision,
    tool_call_title, tool_kind_label,
};
pub use larkline_kernel::domain::acp::{
    AcpRunContext, AcpRunInteraction, DiffContent, ElicitationContentValue, ElicitationOutcome,
    ElicitationRequest, ElicitationRequestRejection, PermissionOption, PermissionOutcome,
    PermissionPolicyDecision, PermissionRequest, ToolCallContent, ToolCallFields, ToolCallLocation,
    ToolCallUpdate, ToolCategory, ToolKind,
};
pub use larkline_kernel::domain::acp_ports::AcpInteractionHandler;
use larkline_kernel::domain::permission::PermissionOptionKind;

fn map_tool_kind(kind: SdkToolKind) -> ToolKind {
    match kind {
        SdkToolKind::Read => ToolKind::Read,
        SdkToolKind::Edit => ToolKind::Edit,
        SdkToolKind::Delete => ToolKind::Delete,
        SdkToolKind::Move => ToolKind::Move,
        SdkToolKind::Search => ToolKind::Search,
        SdkToolKind::Execute => ToolKind::Execute,
        SdkToolKind::Think => ToolKind::Think,
        SdkToolKind::Fetch => ToolKind::Fetch,
        SdkToolKind::SwitchMode => ToolKind::SwitchMode,
        _ => ToolKind::Other,
    }
}

fn map_option_kind(kind: SdkPermissionOptionKind) -> PermissionOptionKind {
    match kind {
        SdkPermissionOptionKind::AllowOnce => PermissionOptionKind::AllowOnce,
        SdkPermissionOptionKind::AllowAlways => PermissionOptionKind::AllowAlways,
        SdkPermissionOptionKind::RejectOnce => PermissionOptionKind::RejectOnce,
        SdkPermissionOptionKind::RejectAlways => PermissionOptionKind::RejectAlways,
        _ => PermissionOptionKind::Other,
    }
}

fn map_tool_call(update: SdkToolCallUpdate) -> ToolCallUpdate {
    let fields = update.fields;
    let content = fields.content.map(|items| {
        items
            .into_iter()
            .map(|item| match item {
                SdkToolCallContent::Diff(diff) => ToolCallContent::Diff(DiffContent {
                    path: diff.path,
                    old_text: diff.old_text,
                    new_text: diff.new_text,
                }),
                _ => ToolCallContent::Other,
            })
            .collect()
    });
    ToolCallUpdate {
        tool_call_id: update.tool_call_id.0.to_string(),
        fields: ToolCallFields {
            title: fields.title,
            name: fields.name,
            kind: fields.kind.map(map_tool_kind),
            raw_input: fields.raw_input,
            locations: fields.locations.map(|locations| {
                locations
                    .into_iter()
                    .map(|location| ToolCallLocation {
                        path: location.path,
                    })
                    .collect()
            }),
            content,
        },
    }
}

/// Convert an SDK permission request into the application contract.
pub fn permission_request_from_sdk(
    request_id: String,
    request: RequestPermissionRequest,
) -> PermissionRequest {
    PermissionRequest {
        request_id,
        session_id: request.session_id.0.to_string(),
        tool_call: map_tool_call(request.tool_call),
        options: request
            .options
            .into_iter()
            .map(|option| PermissionOption {
                option_id: option.option_id.0.to_string(),
                name: option.name,
                kind: map_option_kind(option.kind),
            })
            .collect(),
    }
}

/// Extract the form-mode fields from an SDK elicitation request.
pub fn elicitation_request_from_sdk(
    request_id: String,
    request: CreateElicitationRequest,
    raw_requested_schema: Option<serde_json::Value>,
) -> Result<ElicitationRequest, ElicitationRequestRejection> {
    let CreateElicitationRequest { mode, message, .. } = request;
    let ElicitationMode::Form(form) = mode else {
        return Err(ElicitationRequestRejection::UnsupportedMode);
    };
    let (session_id, tool_call_id) = match form.scope {
        ElicitationScope::Session(scope) => (
            scope.session_id.0.to_string(),
            scope.tool_call_id.map(|id| id.0.to_string()),
        ),
        ElicitationScope::Request(_) => {
            return Err(ElicitationRequestRejection::MissingSession);
        }
        _ => return Err(ElicitationRequestRejection::MissingSession),
    };
    let requested_schema =
        serde_json::to_value(&form.requested_schema).unwrap_or(serde_json::Value::Null);
    Ok(ElicitationRequest {
        request_id,
        session_id,
        tool_call_id,
        message,
        requested_schema,
        raw_requested_schema,
    })
}

/// Convert a core permission outcome into the SDK response type.
pub fn sdk_permission_outcome(outcome: PermissionOutcome) -> RequestPermissionOutcome {
    match outcome {
        PermissionOutcome::Selected { option_id } => {
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option_id))
        }
        PermissionOutcome::Cancelled => RequestPermissionOutcome::Cancelled,
    }
}

/// Convert a core elicitation outcome into the SDK action type.
pub fn sdk_elicitation_outcome(outcome: ElicitationOutcome) -> ElicitationAction {
    match outcome {
        ElicitationOutcome::Accept { content } => {
            let content = content
                .into_iter()
                .map(|(key, value)| {
                    let value = match value {
                        ElicitationContentValue::String(text) => {
                            SdkElicitationContentValue::String(text)
                        }
                        ElicitationContentValue::Integer(number) => {
                            SdkElicitationContentValue::Integer(number)
                        }
                        ElicitationContentValue::Number(text) => {
                            SdkElicitationContentValue::Number(text.parse().unwrap_or(0.0))
                        }
                        ElicitationContentValue::Boolean(flag) => {
                            SdkElicitationContentValue::Boolean(flag)
                        }
                        ElicitationContentValue::StringArray(items) => {
                            SdkElicitationContentValue::StringArray(items)
                        }
                    };
                    (key, value)
                })
                .collect::<BTreeMap<_, _>>();
            ElicitationAction::Accept(ElicitationAcceptAction::new().content(content))
        }
        ElicitationOutcome::Decline => ElicitationAction::Decline,
        ElicitationOutcome::Cancel => ElicitationAction::Cancel,
    }
}

/// Convert a pure policy decision into an SDK outcome using the original
/// options (kept for headless adapter decisions).
pub fn policy_outcome(
    decision: PermissionPolicyDecision,
    options: &[PermissionOption],
) -> RequestPermissionOutcome {
    match decision {
        PermissionPolicyDecision::Selected { option_index, .. } => options
            .get(option_index)
            .map(|option| {
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    option.option_id.clone(),
                ))
            })
            .unwrap_or(RequestPermissionOutcome::Cancelled),
        PermissionPolicyDecision::Cancelled { .. }
        | PermissionPolicyDecision::RequiresApproval { .. } => RequestPermissionOutcome::Cancelled,
    }
}

pub fn auto_reject_outcome(options: &[PermissionOption]) -> RequestPermissionOutcome {
    sdk_permission_outcome(larkline_core::application::interactions::auto_reject_outcome(options))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option(id: &str, kind: PermissionOptionKind) -> PermissionOption {
        PermissionOption {
            option_id: id.to_string(),
            name: id.to_string(),
            kind,
        }
    }

    #[test]
    fn auto_reject_prefers_reject_once_even_when_reject_always_is_last() {
        let options = vec![
            option("allow", PermissionOptionKind::AllowOnce),
            option("reject-once", PermissionOptionKind::RejectOnce),
            option("reject-always", PermissionOptionKind::RejectAlways),
        ];
        assert_eq!(
            auto_reject_outcome(&options),
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new("reject-once"))
        );
    }

    #[test]
    fn auto_reject_falls_back_to_reject_always_then_cancelled() {
        assert_eq!(
            auto_reject_outcome(&[option("reject-always", PermissionOptionKind::RejectAlways)]),
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new("reject-always"))
        );
        assert_eq!(
            auto_reject_outcome(&[option("allow", PermissionOptionKind::AllowOnce)]),
            RequestPermissionOutcome::Cancelled
        );
    }
}
