//! Chat/group provisioning for `/new` sessions.
//!
//! Creating a session creates a new ordinary Feishu group chat and invites
//! the requester (their open_id is the only member passed by the bridge).
//! The production implementation calls the OpenAPI
//! `POST /open-apis/im/v1/chats` endpoint with `user_id_type=open_id`; tests
//! inject a fake provisioner through `Bridge::with_chat_provisioner`.

use crate::{RestClient, RestError};
use async_trait::async_trait;
use larkline_contract::ports::chat::ChatProvisionError;
use larkline_i18n::Localizer;
use serde_json::{Value, json};

/// Path of the Feishu create-chat endpoint.
pub const CREATE_CHAT_PATH: &str = "/open-apis/im/v1/chats";
/// Path + query selecting `open_id` as the user id type.
///
/// `RestClient::post` is used instead of `RestClient::request` because the
/// bridge crate does not depend on `reqwest` directly; the query is carried in
/// the URL and `RestClient::post` forwards it through `request(Method::POST, ..)`.
pub const CREATE_CHAT_PATH_WITH_QUERY: &str = "/open-apis/im/v1/chats?user_id_type=open_id";

pub use larkline_contract::model::chat::CreatedChat;

/// Creates the Feishu group chat backing a new session.
#[async_trait]
pub trait ChatProvisioner: Send + Sync {
    /// Create an ordinary group named `name` containing `member_open_ids`.
    ///
    /// The first member is normally the requester, who is also made the
    /// group owner. Errors are localized user-facing messages.
    async fn create_group(
        &self,
        name: &str,
        member_open_ids: &[String],
        locale: Localizer,
    ) -> Result<CreatedChat, ChatProvisionError>;
}

/// Production provisioner backed by an authenticated [`RestClient`].
#[derive(Clone)]
pub struct RestChatProvisioner {
    rest: RestClient,
}

impl RestChatProvisioner {
    pub fn new(rest: RestClient) -> Self {
        Self { rest }
    }
}

#[async_trait]
impl ChatProvisioner for RestChatProvisioner {
    async fn create_group(
        &self,
        name: &str,
        member_open_ids: &[String],
        locale: Localizer,
    ) -> Result<CreatedChat, ChatProvisionError> {
        let body =
            create_chat_body(name, member_open_ids, locale).map_err(ChatProvisionError::Failed)?;
        let value = self
            .rest
            .post(CREATE_CHAT_PATH_WITH_QUERY, &body)
            .await
            .map_err(|error| map_create_chat_error(&error, locale))?;
        let chat_id = parse_chat_id(&value).ok_or_else(|| {
            ChatProvisionError::Failed(locale.t("lark.chat.create_missing_chat_id", &[]))
        })?;
        Ok(CreatedChat {
            chat_id,
            name: value
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| name.trim())
                .to_string(),
        })
    }
}

/// Build the JSON body for `POST /open-apis/im/v1/chats`.
///
/// The first member is the requester and becomes `owner_id`; duplicated or
/// blank ids are dropped while preserving order. New session chats are always
/// ordinary (`chat_mode: "group"`) groups.
pub fn create_chat_body(
    name: &str,
    member_open_ids: &[String],
    locale: Localizer,
) -> Result<Value, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(locale.t("lark.chat.create_empty_name", &[]));
    }
    let mut members: Vec<&str> = Vec::new();
    for id in member_open_ids {
        let id = id.trim();
        if id.is_empty() || members.contains(&id) {
            continue;
        }
        members.push(id);
    }
    if members.is_empty() {
        return Err(locale.t("lark.chat.create_missing_member", &[]));
    }
    let owner_id = members[0];
    Ok(json!({
        "name": name,
        "chat_mode": "group",
        "owner_id": owner_id,
        "user_id_list": members,
    }))
}

/// Extract the chat id from an unwrapped Chat API `data` payload.
///
/// Accepts a nested `data.chat_id` too so callers/tests can feed a raw
/// envelope without depending on `RestClient`'s envelope unwrapping.
pub fn parse_chat_id(value: &Value) -> Option<String> {
    let id = value.get("chat_id").and_then(Value::as_str).or_else(|| {
        value
            .get("data")
            .and_then(|data| data.get("chat_id"))
            .and_then(Value::as_str)
    })?;
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// Translate a REST/API failure into an actionable localized error with the
/// `im:chat` permission guidance.
pub fn map_create_chat_error(error: &RestError, locale: Localizer) -> ChatProvisionError {
    let raw = error.to_string();
    let permission = match error {
        RestError::Api { code, message } => {
            matches!(*code, 99991672 | 99991679) || looks_like_permission(message)
        }
        RestError::Message(message) => looks_like_permission(message),
        RestError::Http(_) => false,
    };
    if permission {
        ChatProvisionError::PermissionDenied(larkline_i18n::tr!(
            locale,
            "lark.chat.create_permission_denied",
            raw = raw
        ))
    } else {
        ChatProvisionError::Failed(larkline_i18n::tr!(
            locale,
            "lark.chat.create_failed",
            raw = raw
        ))
    }
}

fn looks_like_permission(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("im:chat")
        || lower.contains("scope")
        || lower.contains("permission")
        || lower.contains("access denied")
        || lower.contains("forbidden")
        || lower.contains("unauthorized")
        || lower.contains("http 401")
        || lower.contains("http 403")
        || text.contains("无权限")
        || text.contains("权限不足")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn create_chat_body_includes_name_members_and_requester_owner() {
        let members = vec![
            "ou_requester".to_string(),
            "ou_other".to_string(),
            "ou_other".to_string(),
            " ".to_string(),
        ];
        let body = create_chat_body("  refactor chat  ", &members, Localizer::zh()).expect("body");
        assert_eq!(
            body,
            json!({
                "name": "refactor chat",
                "chat_mode": "group",
                "owner_id": "ou_requester",
                "user_id_list": ["ou_requester", "ou_other"],
            })
        );
        assert!(CREATE_CHAT_PATH.ends_with("/open-apis/im/v1/chats"));
        assert_eq!(
            CREATE_CHAT_PATH_WITH_QUERY,
            "/open-apis/im/v1/chats?user_id_type=open_id"
        );
    }

    #[test]
    fn create_chat_body_rejects_blank_name_and_missing_members() {
        assert!(create_chat_body("   ", &["ou_1".to_string()], Localizer::zh()).is_err());
        assert!(create_chat_body("ops", &[], Localizer::zh()).is_err());
        assert!(create_chat_body("ops", &["  ".to_string()], Localizer::zh()).is_err());
    }

    #[test]
    fn parse_chat_id_accepts_data_payload_and_rejects_empty() {
        assert_eq!(
            parse_chat_id(&json!({ "chat_id": "oc_created", "name": "ops" })).as_deref(),
            Some("oc_created")
        );
        assert_eq!(
            parse_chat_id(&json!({ "data": { "chat_id": " oc_nested " } })).as_deref(),
            Some("oc_nested")
        );
        assert_eq!(parse_chat_id(&json!({ "chat_id": "  " })), None);
        assert_eq!(parse_chat_id(&json!({})), None);
    }

    #[test]
    fn permission_errors_include_im_chat_guidance() {
        let scope_err = RestError::Api {
            code: 99991672,
            message: "Access denied. One of the following scopes is required: [im:chat]"
                .to_string(),
        };
        let mapped = map_create_chat_error(&scope_err, Localizer::zh());
        assert!(matches!(mapped, ChatProvisionError::PermissionDenied(_)));
        let text = mapped.to_string();
        assert!(text.contains("im:chat"), "{text}");
        assert!(text.contains("权限"), "{text}");
        assert!(text.contains("99991672"), "{text}");

        let http_403 = RestError::Message(
            "http 403 Forbidden from /open-apis/im/v1/chats: denied".to_string(),
        );
        let mapped = map_create_chat_error(&http_403, Localizer::zh());
        assert!(matches!(mapped, ChatProvisionError::PermissionDenied(_)));
        let text = mapped.to_string();
        assert!(text.contains("im:chat"), "{text}");
        assert!(text.contains("权限"), "{text}");
    }

    #[test]
    fn generic_api_errors_still_include_permission_hint() {
        let err = RestError::Api {
            code: 232001,
            message: "invalid chat name".to_string(),
        };
        let mapped = map_create_chat_error(&err, Localizer::zh());
        assert!(matches!(mapped, ChatProvisionError::Failed(_)));
        let text = mapped.to_string();
        assert!(text.contains("创建群聊失败"), "{text}");
        assert!(text.contains("invalid chat name"), "{text}");
        assert!(text.contains("im:chat"), "{text}");
    }
}
