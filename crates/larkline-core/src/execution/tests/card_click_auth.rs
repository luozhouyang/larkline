use super::*;
use crate::config::{Access, ProfileConfig, ProfileMode, ProviderId, SecretInput, TenantBrand};
use crate::test_support::{FailingOwnerDirectory, TestBridge};
use async_trait::async_trait;
use larkline_contract::model::action::{
    CardActionContext, CardActionEvent, CardActionOperator, CardActionPayload,
};
use larkline_contract::ports::callback::{
    AGENT_CALLBACK_ACTION, CallbackAuthPort, CallbackExpected, CallbackPayload, CallbackRejection,
};
use larkline_contract::ports::owner::{OwnerDirectory, OwnerInfo};
use serde_json::json;

struct FixedOwner(Option<String>);

#[async_trait]
impl OwnerDirectory for FixedOwner {
    async fn fetch_owner(&self, _app_id: &str) -> Result<Option<OwnerInfo>, String> {
        Ok(self.0.clone().map(|open_id| OwnerInfo { open_id }))
    }
}

struct AcceptValidToken;

impl CallbackAuthPort for AcceptValidToken {
    fn verify(
        &self,
        token: &str,
        expected: &CallbackExpected,
    ) -> Result<CallbackPayload, CallbackRejection> {
        if token != "valid" || expected.action != AGENT_CALLBACK_ACTION {
            return Err(CallbackRejection::BadSignature);
        }
        Ok(CallbackPayload {
            r: "run-1".into(),
            s: expected.scope.clone(),
            c: expected.chat_id.clone(),
            o: expected.operator_open_id.clone(),
            a: expected.action.clone(),
            exp: i64::MAX,
            fp: "fp".into(),
            n: "nonce".into(),
            kv: 1,
        })
    }
}

fn profile_with(access: Option<Access>, mode: ProfileMode) -> ProfileConfig {
    let mut profile = ProfileConfig::new(
        ProviderId::new("claude"),
        "app_owner",
        SecretInput::Plain("secret".into()),
        TenantBrand::Feishu,
    );
    profile.mode = mode;
    profile.access = access;
    profile
}

fn click_action(operator: &str, chat_id: &str, token: &str) -> CardActionEvent {
    CardActionEvent {
        operator: CardActionOperator {
            open_id: Some(operator.into()),
            ..Default::default()
        },
        action: CardActionPayload {
            value: json!({
                "__bridge_cb": true,
                "bridge_token": token,
                "choice": "yes",
            }),
            form_value: None,
            raw: json!({}),
        },
        card_context: Some(CardActionContext {
            open_chat_id: Some(chat_id.into()),
            open_message_id: Some("om_card".into()),
            ..Default::default()
        }),
        raw: json!({}),
    }
}

async fn click_queued(
    owner_source: Arc<dyn OwnerDirectory>,
    profile: ProfileConfig,
    operator: &str,
    chat_id: &str,
    token: &str,
) -> bool {
    let root = tempfile::tempdir().unwrap();
    let bridge = TestBridge::with_owner_and_callback_auth(
        root.path(),
        profile,
        owner_source,
        Arc::new(AcceptValidToken),
    );
    let result = bridge
        .core
        .handle_card_action(&click_action(operator, chat_id, token))
        .await;
    assert!(
        result.is_none(),
        "agent callbacks are forwarded, not text-replied"
    );
    let queued = !bridge.core.queued_scope_list().is_empty();
    bridge.core.pending.lock().unwrap().cancel(chat_id);
    queued
}

#[tokio::test]
async fn card_click_allows_runtime_owner_without_static_lists() {
    assert!(
        click_queued(
            Arc::new(FixedOwner(Some("ou_owner".into()))),
            profile_with(None, ProfileMode::Personal),
            "ou_owner",
            "oc_click",
            "valid",
        )
        .await
    );
}

#[tokio::test]
async fn card_click_denies_non_owner_and_owner_lookup_failures_fail_closed() {
    assert!(
        !click_queued(
            Arc::new(FixedOwner(Some("ou_owner".into()))),
            profile_with(None, ProfileMode::Personal),
            "ou_other",
            "oc_click",
            "valid",
        )
        .await
    );
    assert!(
        !click_queued(
            Arc::new(FailingOwnerDirectory::failure("offline")),
            profile_with(None, ProfileMode::Personal),
            "ou_owner",
            "oc_click",
            "valid",
        )
        .await
    );
    assert!(
        !click_queued(
            Arc::new(FailingOwnerDirectory::failure("offline")),
            profile_with(None, ProfileMode::Personal),
            "ou_other",
            "oc_click",
            "bad-token",
        )
        .await
    );
}

#[tokio::test]
async fn card_click_keeps_static_access_and_team_mode_and_can_use_owner_when_static_absent() {
    let allowed_user = profile_with(
        Some(Access {
            allowed_users: vec!["ou_static".into()],
            ..Access::default()
        }),
        ProfileMode::Personal,
    );
    assert!(
        click_queued(
            Arc::new(FailingOwnerDirectory::failure("offline")),
            allowed_user,
            "ou_static",
            "oc_other",
            "valid",
        )
        .await
    );

    let allowed_chat = profile_with(
        Some(Access {
            allowed_chats: vec!["oc_allowed".into()],
            ..Access::default()
        }),
        ProfileMode::Personal,
    );
    assert!(
        click_queued(
            Arc::new(FailingOwnerDirectory::failure("offline")),
            allowed_chat,
            "ou_other",
            "oc_allowed",
            "valid",
        )
        .await
    );

    assert!(
        click_queued(
            Arc::new(FailingOwnerDirectory::failure("offline")),
            profile_with(None, ProfileMode::Team),
            "ou_anyone",
            "oc_any",
            "valid",
        )
        .await
    );
}
