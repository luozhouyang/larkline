//! ACP protocol surface for larkline.
//!
//! All wire types, request/response/notification structures, enums, and
//! constructors come from the official `agent-client-protocol` Rust SDK's
//! stable v1 schema. This module only re-exports those types and keeps the
//! small larkline-specific helpers/aliases (initialize policy, capability
//! predicates, content-block helpers, and child-session detection) that do not
//! duplicate any wire definition.

pub use agent_client_protocol::schema::ProtocolVersion;
pub use agent_client_protocol::v1::schema::*;

/// Protocol version negotiated by larkline.
pub const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::V1;
/// Client identity reported in `initialize`.
pub const CLIENT_NAME: &str = "larkline";

/// Alias matching the ACP docs' "clientInfo" concept.
pub type ClientInfo = Implementation;

/// Capabilities larkline advertises in `initialize`: form elicitation only.
/// Unsupported `fs`, `terminal`, and `auth.terminal` capabilities stay at the
/// SDK's explicit/default `false` values (per the amended design contract),
/// and URL elicitation is omitted.
pub fn client_capabilities() -> ClientCapabilities {
    ClientCapabilities::new()
        .elicitation(ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()))
}

/// Build larkline's `initialize` request using SDK schema types.
pub fn initialize_request() -> InitializeRequest {
    InitializeRequest::new(PROTOCOL_VERSION)
        .client_capabilities(client_capabilities())
        .client_info(Implementation::new(CLIENT_NAME, env!("CARGO_PKG_VERSION")))
}

/// Convenience constructor for a text prompt content block.
pub fn text_block(text: impl Into<String>) -> ContentBlock {
    ContentBlock::Text(TextContent::new(text))
}

/// Convenience constructor for an inline image prompt content block.
pub fn image_block(data: impl Into<String>, mime_type: impl Into<String>) -> ContentBlock {
    ContentBlock::Image(ImageContent::new(data, mime_type))
}

/// Convenience constructor for an inline audio prompt content block.
pub fn audio_block(data: impl Into<String>, mime_type: impl Into<String>) -> ContentBlock {
    ContentBlock::Audio(AudioContent::new(data, mime_type))
}

/// Capability predicates over an `InitializeResponse` using SDK fields.
///
/// The SDK schema types are non-exhaustive and expose capability markers as
/// optional structs; these helpers keep the bridge's feature-detection code
/// readable without defining another wire model.
pub trait InitializeResponseExt {
    fn supports_image(&self) -> bool;
    fn supports_audio(&self) -> bool;
    fn supports_embedded_context(&self) -> bool;
    fn supports_load_session(&self) -> bool;
    fn supports_resume(&self) -> bool;
    fn supports_list(&self) -> bool;
    fn supports_close(&self) -> bool;
    // `session/fork` is Phase 2 / not part of the current MVP and SDK 5.9's
    // stable v1 schema gates its capability marker/request types behind the
    // disabled `unstable_session_fork` feature, so no fork helper is exposed.
}

impl InitializeResponseExt for InitializeResponse {
    fn supports_image(&self) -> bool {
        self.agent_capabilities.prompt_capabilities.image
    }

    fn supports_audio(&self) -> bool {
        self.agent_capabilities.prompt_capabilities.audio
    }

    fn supports_embedded_context(&self) -> bool {
        self.agent_capabilities.prompt_capabilities.embedded_context
    }

    fn supports_load_session(&self) -> bool {
        self.agent_capabilities.load_session
    }

    fn supports_resume(&self) -> bool {
        self.agent_capabilities
            .session_capabilities
            .resume
            .is_some()
    }

    fn supports_list(&self) -> bool {
        self.agent_capabilities.session_capabilities.list.is_some()
    }

    fn supports_close(&self) -> bool {
        self.agent_capabilities.session_capabilities.close.is_some()
    }
}

/// Helper for OpenCode's `_meta["opencode/child-session"]` session marker.
pub trait SessionInfoExt {
    fn is_child_session(&self) -> bool;
}

impl SessionInfoExt for SessionInfo {
    fn is_child_session(&self) -> bool {
        self.meta
            .as_ref()
            .and_then(|meta| meta.get("opencode/child-session"))
            .is_some_and(|value| !value.is_null() && value != &serde_json::Value::Bool(false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn initialize_request_declares_form_elicitation_and_client_info() {
        let request = initialize_request();
        let value = serde_json::to_value(&request).expect("serialize initialize request");
        assert_eq!(value["protocolVersion"], 1);
        assert_eq!(value["clientInfo"]["name"], "larkline");
        assert_eq!(value["clientInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            value["clientCapabilities"]["elicitation"]["form"],
            json!({})
        );
        assert!(
            value["clientCapabilities"]["elicitation"]
                .get("url")
                .is_none()
        );
        // Amended design contract: the SDK serializes unsupported capability
        // defaults explicitly as false; URL elicitation stays omitted.
        let caps = &value["clientCapabilities"];
        assert_eq!(caps["terminal"], json!(false));
        assert_eq!(caps["fs"]["readTextFile"], json!(false));
        assert_eq!(caps["fs"]["writeTextFile"], json!(false));
        assert_eq!(caps["auth"]["terminal"], json!(false));
        assert!(caps["elicitation"].get("url").is_none());
    }

    #[test]
    fn initialize_response_parses_opencode_capabilities_and_ignores_unknown_fields() {
        let raw = json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": true,
                "mcpCapabilities": { "http": true, "sse": true },
                "promptCapabilities": {
                    "embeddedContext": true,
                    "image": true
                },
                "sessionCapabilities": {
                    "close": {},
                    "list": {},
                    "resume": {}
                },
                "futureCapability": 42
            },
            "authMethods": [{
                "description": "Run `opencode auth login` in the terminal",
                "name": "Login with opencode",
                "id": "opencode-login"
            }],
            "agentInfo": { "name": "OpenCode", "version": "1.19.6", "extra": true },
            "unknownTopLevel": "ignored"
        });
        let response: InitializeResponse = serde_json::from_value(raw).expect("parse initialize");
        assert_eq!(response.protocol_version, ProtocolVersion::V1);
        assert!(response.supports_load_session());
        assert!(response.supports_image());
        assert!(!response.supports_audio());
        assert!(response.supports_embedded_context());
        assert!(response.supports_resume());
        assert!(response.supports_list());
        assert!(response.supports_close());
        assert_eq!(response.auth_methods.len(), 1);
        let info = response.agent_info.expect("agent info");
        assert_eq!(info.version, "1.19.6");
    }

    #[test]
    fn initialize_response_defaults_missing_fields_and_false_markers() {
        let raw = json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "sessionCapabilities": {
                    "resume": false,
                    "list": null
                }
            }
        });
        let response: InitializeResponse = serde_json::from_value(raw).expect("parse minimal");
        assert!(!response.supports_image());
        assert!(!response.supports_resume());
        assert!(!response.supports_list());
        assert!(response.auth_methods.is_empty());
        assert!(response.agent_info.is_none());
    }

    #[test]
    fn sdk_session_types_match_opencode_shapes() {
        let new: NewSessionResponse = serde_json::from_value(json!({
            "sessionId": "ses_1",
            "configOptions": [{
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "p/m",
                "options": [{ "value": "p/m", "name": "Model M" }],
                "extra": true
            }]
        }))
        .expect("parse session/new");
        assert_eq!(new.session_id.0.as_ref(), "ses_1");
        assert_eq!(new.config_options.expect("config options").len(), 1);

        let list: ListSessionsResponse = serde_json::from_value(json!({
            "sessions": [
                { "sessionId": "parent", "cwd": "/repo", "title": "Main" },
                {
                    "sessionId": "child",
                    "cwd": "/repo",
                    "_meta": { "opencode/child-session": { "id": "child" } }
                }
            ],
            "nextCursor": "next",
            "unknown": true
        }))
        .expect("parse session/list");
        assert_eq!(list.sessions.len(), 2);
        assert!(!list.sessions[0].is_child_session());
        assert!(list.sessions[1].is_child_session());
        assert_eq!(list.next_cursor.as_deref(), Some("next"));
    }

    #[test]
    fn prompt_and_content_helpers_serialize_sdk_blocks() {
        let request = PromptRequest::new(
            "ses_1",
            vec![
                text_block("hello"),
                image_block("aGk=", "image/png"),
                audio_block("YXVkaW8=", "audio/wav"),
            ],
        );
        let value = serde_json::to_value(&request).expect("serialize prompt");
        assert_eq!(value["sessionId"], "ses_1");
        assert_eq!(
            value["prompt"],
            json!([
                { "type": "text", "text": "hello" },
                { "type": "image", "data": "aGk=", "mimeType": "image/png" },
                { "type": "audio", "data": "YXVkaW8=", "mimeType": "audio/wav" }
            ])
        );
    }

    #[test]
    fn permission_and_elicitation_parse_sdk_shapes() {
        let permission: RequestPermissionRequest = serde_json::from_value(json!({
            "sessionId": "ses_1",
            "toolCall": {
                "toolCallId": "call_1",
                "title": "Run ls",
                "kind": "execute",
                "status": "pending",
                "rawInput": { "command": "ls" },
                "locations": [{ "path": "/repo" }],
                "unknownField": true
            },
            "options": [
                { "optionId": "opt_1", "name": "Allow once", "kind": "allow_once" },
                { "optionId": "opt_2", "name": "Reject once", "kind": "reject_once" }
            ],
            "unknown": true
        }))
        .expect("parse permission params");
        assert_eq!(permission.session_id.0.as_ref(), "ses_1");
        assert_eq!(permission.tool_call.tool_call_id.0.as_ref(), "call_1");
        assert_eq!(permission.options.len(), 2);
        assert!(matches!(
            permission.options[0].kind,
            PermissionOptionKind::AllowOnce
        ));

        let permission_response = RequestPermissionResponse::new(
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new("opt_1")),
        );
        assert_eq!(
            serde_json::to_value(&permission_response).unwrap(),
            json!({ "outcome": { "outcome": "selected", "optionId": "opt_1" } })
        );
        let cancelled = RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled);
        assert_eq!(
            serde_json::to_value(&cancelled).unwrap(),
            json!({ "outcome": { "outcome": "cancelled" } })
        );

        let elicitation: CreateElicitationRequest = serde_json::from_value(json!({
            "sessionId": "ses_1",
            "toolCallId": "call_1",
            "mode": "form",
            "message": "Pick one",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "choice": { "type": "string", "enum": ["a", "b"] }
                },
                "required": ["choice"]
            },
            "unknown": true
        }))
        .expect("parse elicitation params");
        assert!(matches!(elicitation.mode, ElicitationMode::Form(_)));

        let declined = CreateElicitationResponse::new(ElicitationAction::Decline);
        assert_eq!(
            serde_json::to_value(&declined).unwrap(),
            json!({ "action": "decline" })
        );
        let cancelled = CreateElicitationResponse::new(ElicitationAction::Cancel);
        assert_eq!(
            serde_json::to_value(&cancelled).unwrap(),
            json!({ "action": "cancel" })
        );
    }
}
