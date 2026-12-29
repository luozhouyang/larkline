use super::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};

use async_trait::async_trait;
use chrono::{Duration, Utc};

use larkline_kernel::domain::interaction::{
    PermissionOption, QuestionAnswer, QuestionOption, QuestionRequest, UserQuestion,
};
use larkline_kernel::domain::permission::PermissionOptionKind;
use larkline_kernel::domain::{InteractionStatus, PendingInteraction};

use larkline_contract::ports::durable::InteractionRepository;
use larkline_contract::ports::owner::AdminPolicy;
use larkline_contract::ports::repositories::RepositoryError;

const BASE_MS: i64 = 1_700_000_000_000;

struct TestClock {
    now_ms: AtomicI64,
}

impl TestClock {
    fn new(now_ms: i64) -> Self {
        Self {
            now_ms: AtomicI64::new(now_ms),
        }
    }

    fn advance_ms(&self, delta: i64) {
        self.now_ms.fetch_add(delta, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now_ms(&self) -> i64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
struct FakeRepo {
    rows: Mutex<HashMap<InteractionId, PendingInteraction>>,
}

impl FakeRepo {
    fn get_row(&self, id: &InteractionId) -> Option<PendingInteraction> {
        self.rows.lock().unwrap().get(id).cloned()
    }
}

#[async_trait]
impl InteractionRepository for FakeRepo {
    async fn insert(&self, interaction: &PendingInteraction) -> Result<(), RepositoryError> {
        let mut rows = self.rows.lock().unwrap();
        if rows.contains_key(&interaction.id) {
            return Err(RepositoryError("duplicate interaction".into()));
        }
        rows.insert(interaction.id.clone(), interaction.clone());
        Ok(())
    }

    async fn get(&self, id: &InteractionId) -> Result<Option<PendingInteraction>, RepositoryError> {
        Ok(self.get_row(id))
    }

    async fn list_pending(&self) -> Result<Vec<PendingInteraction>, RepositoryError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|row| !row.status.is_terminal())
            .cloned()
            .collect())
    }

    async fn list_by_turn(
        &self,
        turn_id: &TurnId,
    ) -> Result<Vec<PendingInteraction>, RepositoryError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|row| row.turn_id == *turn_id)
            .cloned()
            .collect())
    }

    async fn resolve(
        &self,
        id: &InteractionId,
        status: InteractionStatus,
        responder_user_id: Option<&str>,
        response: Option<&InteractionResponse>,
        responded_at: chrono::DateTime<Utc>,
    ) -> Result<bool, RepositoryError> {
        let mut rows = self.rows.lock().unwrap();
        let Some(row) = rows.get_mut(id) else {
            return Ok(false);
        };
        if row.status.is_terminal() || !status.is_terminal() {
            return Ok(false);
        }
        row.status = status;
        row.responder_user_id = responder_user_id.map(str::to_string);
        row.response = response.cloned();
        row.responded_at = Some(responded_at);
        Ok(true)
    }

    async fn cancel_for_turn(
        &self,
        turn_id: &TurnId,
        reason: &str,
    ) -> Result<usize, RepositoryError> {
        let mut rows = self.rows.lock().unwrap();
        let mut count = 0;
        for row in rows.values_mut() {
            if row.turn_id == *turn_id && !row.status.is_terminal() {
                row.status = InteractionStatus::Cancelled;
                row.response = Some(InteractionResponse::Cancelled {
                    reason: reason.to_string(),
                });
                row.responded_at = Some(Utc::now());
                count += 1;
            }
        }
        Ok(count)
    }

    async fn expire_due(&self, now: chrono::DateTime<Utc>) -> Result<usize, RepositoryError> {
        let mut rows = self.rows.lock().unwrap();
        let mut count = 0;
        for row in rows.values_mut() {
            if !row.status.is_terminal() && row.is_expired(now) {
                row.status = InteractionStatus::Expired;
                row.responded_at = Some(now);
                count += 1;
            }
        }
        Ok(count)
    }
}

struct AllowList(Vec<&'static str>);

impl AdminPolicy for AllowList {
    fn is_admin(&self, sender_open_id: &str, _owner_open_id: Option<&str>) -> bool {
        self.0.contains(&sender_open_id)
    }
}

fn permission_options() -> Vec<PermissionOption> {
    vec![
        PermissionOption {
            id: "allow".into(),
            label: "允许一次".into(),
            kind: PermissionOptionKind::AllowOnce,
            provider_option_id: Some("prov-allow".into()),
            description: None,
        },
        PermissionOption {
            id: "allow-always".into(),
            label: "始终允许".into(),
            kind: PermissionOptionKind::AllowAlways,
            provider_option_id: Some("prov-always".into()),
            description: None,
        },
        PermissionOption {
            id: "deny".into(),
            label: "拒绝".into(),
            kind: PermissionOptionKind::RejectOnce,
            provider_option_id: Some("prov-deny".into()),
            description: None,
        },
        PermissionOption {
            id: "custom".into(),
            label: "自定义".into(),
            kind: PermissionOptionKind::Other,
            provider_option_id: Some("prov-custom".into()),
            description: None,
        },
    ]
}

fn permission_request(
    id: &str,
    turn: &str,
    kind: PermissionKind,
    expires_at: Option<DateTime<Utc>>,
) -> PermissionRequest {
    PermissionRequest {
        id: InteractionId::new(id),
        session_id: SessionId::new("session-1"),
        agent_session_id: AgentSessionRecordId::new("agent-session-1"),
        turn_id: TurnId::new(turn),
        provider_id: ProviderId::new("opencode"),
        kind,
        title: "Run shell command".into(),
        description: Some("execute a command".into()),
        resource: Some("/work/repo".into()),
        command: Some("cargo test".into()),
        options: permission_options(),
        expires_at,
    }
}

fn question_request(id: &str, turn: &str) -> QuestionRequest {
    QuestionRequest {
        id: InteractionId::new(id),
        session_id: SessionId::new("session-1"),
        agent_session_id: AgentSessionRecordId::new("agent-session-1"),
        turn_id: TurnId::new(turn),
        provider_id: ProviderId::new("claude"),
        title: "Choose an option".into(),
        questions: vec![UserQuestion {
            id: "q1".into(),
            header: Some("选择".into()),
            question: "选哪个？".into(),
            options: vec![
                QuestionOption {
                    label: "A".into(),
                    description: None,
                },
                QuestionOption {
                    label: "B".into(),
                    description: None,
                },
            ],
            multi_select: false,
            is_other: false,
            is_secret: false,
        }],
        expires_at: None,
    }
}

fn base_time() -> DateTime<Utc> {
    DateTime::from_timestamp_millis(BASE_MS).unwrap()
}

#[tokio::test]
async fn initiator_restriction_and_optional_admin_extension() {
    let repo = Arc::new(FakeRepo::default());
    let clock = Arc::new(TestClock::new(BASE_MS));
    let manager = PermissionManager::new(repo.clone())
        .with_clock(clock.clone())
        .with_admin_policy(Arc::new(AllowList(vec!["admin"])));

    let request = permission_request("p-1", "turn-1", PermissionKind::Command, None);
    let view = manager
        .create_permission(request.clone(), "initiator")
        .await
        .unwrap();
    assert_eq!(view.initiator_user_id.as_deref(), Some("initiator"));
    assert_eq!(view.status, InteractionStatus::Pending);
    assert_eq!(view.expires_at, Some(base_time() + Duration::seconds(300)));

    // Wrong user (even an admin) is denied while the request stays open.
    let denied = manager
        .resolve_permission(&request.id, "admin", PermissionDecision::AllowOnce, None)
        .await
        .unwrap();
    assert!(!denied.applied);
    assert!(!denied.is_allowed());
    assert_eq!(
        denied.denial_reason,
        Some(ResolutionDenialReason::WrongResponder)
    );
    assert_eq!(
        repo.get_row(&request.id).unwrap().status,
        InteractionStatus::Pending
    );
    // Wrong user never consumed the request: the initiator can still answer.
    let allowed = manager
        .resolve_permission(
            &request.id,
            "initiator",
            PermissionDecision::AllowOnce,
            None,
        )
        .await
        .unwrap();
    assert!(allowed.applied);
    assert!(allowed.is_allowed());

    // Optional admin extension: only when the interaction explicitly opts in.
    let request2 = permission_request("p-2", "turn-2", PermissionKind::Command, None);
    manager
        .create_permission_with_context(
            request2.clone(),
            InteractionContext::initiator("initiator").allow_admin(),
        )
        .await
        .unwrap();
    let by_admin = manager
        .resolve_permission(&request2.id, "admin", PermissionDecision::AllowOnce, None)
        .await
        .unwrap();
    assert!(by_admin.applied);
    assert!(by_admin.is_allowed());
}

#[tokio::test]
async fn duplicate_callback_never_reauthorizes() {
    let repo = Arc::new(FakeRepo::default());
    let clock = Arc::new(TestClock::new(BASE_MS));
    let manager = PermissionManager::new(repo.clone()).with_clock(clock.clone());
    let request = permission_request("p-dup", "turn-dup", PermissionKind::Command, None);
    manager
        .create_permission(request.clone(), "initiator")
        .await
        .unwrap();

    let first = manager
        .resolve_permission(
            &request.id,
            "initiator",
            PermissionDecision::AllowAlways,
            None,
        )
        .await
        .unwrap();
    assert!(first.applied);
    assert!(first.is_allowed());
    assert!(first.allow_always_scope.is_some());
    assert_eq!(first.decision, PermissionDecision::AllowAlways);

    let second = manager
        .resolve_permission(
            &request.id,
            "initiator",
            PermissionDecision::AllowAlways,
            None,
        )
        .await
        .unwrap();
    assert!(!second.applied);
    assert!(!second.is_allowed());
    assert!(second.is_duplicate());
    assert_eq!(second.decision, PermissionDecision::DenyOnce);

    // The persisted decision is the original one, not re-authorized.
    let row = repo.get_row(&request.id).unwrap();
    assert_eq!(row.status, InteractionStatus::Responded);
    assert!(matches!(
        row.response,
        Some(InteractionResponse::Permission {
            decision: PermissionDecision::AllowAlways,
            ..
        })
    ));

    // Audit records captured both attempts with operator, result and scope.
    let audits = manager.audit_events();
    let resolved = audits
        .iter()
        .find(|event| event.action == "resolved")
        .expect("resolved audit event");
    assert_eq!(resolved.operator.as_deref(), Some("initiator"));
    assert_eq!(
        resolved.initiator_user_id.as_deref(),
        Some("initiator"),
        "resolved audit must preserve the initiator context"
    );
    assert_eq!(resolved.result, "allowed_always");
    assert_eq!(resolved.original_option_id.as_deref(), Some("prov-always"));
    assert!(resolved.allow_always_scope.is_some());
    assert!(
        audits.iter().any(|event| event.result == "duplicate"
            && event.reason.as_deref() == Some("already_resolved"))
    );
}

#[tokio::test]
async fn timeout_defaults_to_deny_and_expire_due_closes_interactions() {
    let repo = Arc::new(FakeRepo::default());
    let clock = Arc::new(TestClock::new(BASE_MS));
    let manager = PermissionManager::new(repo.clone()).with_clock(clock.clone());
    let request = permission_request("p-exp", "turn-exp", PermissionKind::Command, None);
    manager
        .create_permission(request.clone(), "initiator")
        .await
        .unwrap();
    clock.advance_ms(301_000);

    let resolution = manager
        .resolve_permission(
            &request.id,
            "initiator",
            PermissionDecision::AllowOnce,
            None,
        )
        .await
        .unwrap();
    assert!(resolution.applied);
    assert!(!resolution.is_allowed());
    assert!(resolution.is_expired());
    assert_eq!(resolution.status, InteractionStatus::Expired);
    assert_eq!(resolution.decision, PermissionDecision::DenyOnce);
    let row = repo.get_row(&request.id).unwrap();
    assert_eq!(row.status, InteractionStatus::Expired);
    assert!(matches!(
        row.response,
        Some(InteractionResponse::Permission {
            decision: PermissionDecision::DenyOnce,
            ..
        })
    ));

    // expire_due denies a permission and cancels a question.
    let clock2 = Arc::new(TestClock::new(BASE_MS));
    let repo2 = Arc::new(FakeRepo::default());
    let manager2 = PermissionManager::new(repo2.clone())
        .with_clock(clock2.clone())
        .with_default_timeout_secs(10);
    let permission = permission_request("p-due", "turn-due", PermissionKind::Command, None);
    let question = question_request("q-due", "turn-due");
    manager2
        .create_permission(permission.clone(), "initiator")
        .await
        .unwrap();
    manager2
        .create_question(question.clone(), "initiator")
        .await
        .unwrap();
    clock2.advance_ms(11_000);
    assert_eq!(manager2.expire_due().await.unwrap(), 2);
    let permission_row = repo2.get_row(&permission.id).unwrap();
    assert_eq!(permission_row.status, InteractionStatus::Expired);
    assert!(matches!(
        permission_row.response,
        Some(InteractionResponse::Permission {
            decision: PermissionDecision::DenyOnce,
            ..
        })
    ));
    let question_row = repo2.get_row(&question.id).unwrap();
    assert_eq!(question_row.status, InteractionStatus::Expired);
    assert!(matches!(
        question_row.response,
        Some(InteractionResponse::Cancelled { .. })
    ));
}

#[tokio::test]
async fn question_flow_answers_and_rejects_wrong_user_or_illegal_answer() {
    let repo = Arc::new(FakeRepo::default());
    let clock = Arc::new(TestClock::new(BASE_MS));
    let manager = PermissionManager::new(repo.clone()).with_clock(clock.clone());
    let request = question_request("q-1", "turn-q");
    let view = manager
        .create_question(request.clone(), "initiator")
        .await
        .unwrap();
    assert!(view.is_question());

    let wrong_user = manager
        .resolve_question(
            &request.id,
            "intruder",
            QuestionResponse {
                id: request.id.clone(),
                answers: vec![QuestionAnswer {
                    question_id: "q1".into(),
                    answers: vec!["A".into()],
                }],
            },
        )
        .await
        .unwrap();
    assert!(!wrong_user.applied);
    assert_eq!(
        wrong_user.denial_reason,
        Some(ResolutionDenialReason::WrongResponder)
    );

    let invalid = manager
        .resolve_question(
            &request.id,
            "initiator",
            QuestionResponse {
                id: request.id.clone(),
                answers: vec![QuestionAnswer {
                    question_id: "q1".into(),
                    answers: vec!["C".into()],
                }],
            },
        )
        .await
        .unwrap();
    assert!(!invalid.applied);
    assert!(matches!(
        invalid.denial_reason,
        Some(ResolutionDenialReason::IllegalQuestion(_))
    ));

    let answered = manager
        .resolve_question(
            &request.id,
            "initiator",
            QuestionResponse {
                id: request.id.clone(),
                answers: vec![QuestionAnswer {
                    question_id: "q1".into(),
                    answers: vec!["B".into()],
                }],
            },
        )
        .await
        .unwrap();
    assert!(answered.applied);
    assert_eq!(answered.status, InteractionStatus::Responded);
    let response = answered.response.expect("question response");
    assert_eq!(response.id, request.id);
    assert_eq!(response.answers[0].answers, vec!["B".to_string()]);

    // Duplicate answer is not applied again.
    let duplicate = manager
        .resolve_question(
            &request.id,
            "initiator",
            QuestionResponse {
                id: request.id.clone(),
                answers: vec![QuestionAnswer {
                    question_id: "q1".into(),
                    answers: vec!["A".into()],
                }],
            },
        )
        .await
        .unwrap();
    assert!(!duplicate.applied);
    assert!(duplicate.is_duplicate());
    let audits = manager.audit_events();
    assert!(audits.iter().any(|event| {
        event.interaction_kind == "question"
            && event.result == "answered"
            && event.operator.as_deref() == Some("initiator")
            && event.initiator_user_id.as_deref() == Some("initiator")
    }));
}

#[tokio::test]
async fn provider_option_id_is_preserved_and_audited() {
    let repo = Arc::new(FakeRepo::default());
    let clock = Arc::new(TestClock::new(BASE_MS));
    let manager = PermissionManager::new(repo.clone()).with_clock(clock.clone());

    let request = permission_request("p-prov", "turn-prov", PermissionKind::Command, None);
    manager
        .create_permission(request.clone(), "initiator")
        .await
        .unwrap();
    let standard = manager
        .resolve_permission(
            &request.id,
            "initiator",
            PermissionDecision::AllowOnce,
            None,
        )
        .await
        .unwrap();
    assert!(standard.applied);
    assert_eq!(standard.provider_option_id.as_deref(), Some("prov-allow"));
    assert_eq!(standard.original_option_id.as_deref(), Some("prov-allow"));
    assert_eq!(standard.unified_option_id.as_deref(), Some("allow"));

    let request2 = permission_request("p-custom", "turn-custom", PermissionKind::Other, None);
    manager
        .create_permission(request2.clone(), "initiator")
        .await
        .unwrap();
    let custom = manager
        .resolve_permission(
            &request2.id,
            "initiator",
            PermissionDecision::ProviderOption {
                option_id: "prov-custom".into(),
            },
            None,
        )
        .await
        .unwrap();
    assert!(custom.applied);
    assert_eq!(
        custom.decision,
        PermissionDecision::ProviderOption {
            option_id: "prov-custom".into()
        }
    );
    assert_eq!(custom.provider_option_id.as_deref(), Some("prov-custom"));
    assert_eq!(custom.unified_option_id.as_deref(), Some("custom"));

    let request3 = permission_request("p-illegal", "turn-illegal", PermissionKind::Command, None);
    manager
        .create_permission(request3.clone(), "initiator")
        .await
        .unwrap();
    let illegal = manager
        .resolve_permission(
            &request3.id,
            "initiator",
            PermissionDecision::AllowOnce,
            Some("not-an-option"),
        )
        .await
        .unwrap();
    assert!(!illegal.applied);
    assert!(matches!(
        illegal.denial_reason,
        Some(ResolutionDenialReason::IllegalOption(_))
    ));
    assert_eq!(
        repo.get_row(&request3.id).unwrap().status,
        InteractionStatus::Pending
    );

    let audits = manager.audit_events();
    let custom_audit = audits
        .iter()
        .find(|event| event.interaction_id == request2.id && event.action == "resolved")
        .expect("custom audit event");
    assert_eq!(
        custom_audit.original_option_id.as_deref(),
        Some("prov-custom")
    );
    assert_eq!(custom_audit.operator.as_deref(), Some("initiator"));
    assert_eq!(custom_audit.result, "provider_option");
    assert_eq!(custom_audit.source, InteractionSource::Card);
}

#[tokio::test]
async fn explicit_cancellation_closes_turn_session_and_process_interactions() {
    let repo = Arc::new(FakeRepo::default());
    let clock = Arc::new(TestClock::new(BASE_MS));
    let manager = PermissionManager::new(repo.clone()).with_clock(clock.clone());

    let turn_permission = permission_request("p-turn", "turn-stop", PermissionKind::Command, None);
    let mut turn_question = question_request("q-turn", "turn-stop");
    turn_question.session_id = SessionId::new("session-stop");
    manager
        .create_permission(turn_permission.clone(), "initiator")
        .await
        .unwrap();
    manager
        .create_question(turn_question.clone(), "initiator")
        .await
        .unwrap();
    assert_eq!(
        manager
            .cancel_for_turn(&TurnId::new("turn-stop"), "stopped")
            .await
            .unwrap(),
        2
    );
    for id in [&turn_permission.id, &turn_question.id] {
        let row = repo.get_row(id).unwrap();
        assert_eq!(row.status, InteractionStatus::Cancelled);
        assert!(matches!(
            row.response,
            Some(InteractionResponse::Cancelled { .. })
        ));
    }
    let after_cancel = manager
        .resolve_permission(
            &turn_permission.id,
            "initiator",
            PermissionDecision::AllowOnce,
            None,
        )
        .await
        .unwrap();
    assert!(!after_cancel.applied);
    assert!(!after_cancel.is_allowed());

    let mut session_question = question_request("q-session", "turn-session");
    session_question.session_id = SessionId::new("session-stop");
    manager
        .create_question(session_question.clone(), "initiator")
        .await
        .unwrap();
    assert_eq!(
        manager
            .cancel_for_session(&SessionId::new("session-stop"), "session ended")
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        repo.get_row(&session_question.id).unwrap().status,
        InteractionStatus::Cancelled
    );

    let process_permission =
        permission_request("p-process", "turn-process", PermissionKind::Command, None);
    manager
        .create_permission(process_permission.clone(), "initiator")
        .await
        .unwrap();
    assert_eq!(
        manager.on_process_ended("provider crashed").await.unwrap(),
        1
    );
    assert_eq!(
        repo.get_row(&process_permission.id).unwrap().status,
        InteractionStatus::Cancelled
    );

    // Explicit single cancel.
    let single = permission_request("p-single", "turn-single", PermissionKind::Command, None);
    manager
        .create_permission(single.clone(), "initiator")
        .await
        .unwrap();
    let cancelled = manager
        .cancel(&single.id, "withdrawn", InteractionSource::Provider)
        .await
        .unwrap();
    assert!(cancelled.cancelled);
    assert_eq!(cancelled.status, InteractionStatus::Cancelled);
}

#[tokio::test]
async fn unknown_interactions_default_to_deny() {
    let repo = Arc::new(FakeRepo::default());
    let clock = Arc::new(TestClock::new(BASE_MS));
    let manager = PermissionManager::new(repo.clone()).with_clock(clock.clone());
    let id = InteractionId::new("missing");
    let permission = manager
        .resolve_permission(&id, "initiator", PermissionDecision::AllowOnce, None)
        .await
        .unwrap();
    assert!(!permission.applied);
    assert!(!permission.is_allowed());
    assert_eq!(
        permission.denial_reason,
        Some(ResolutionDenialReason::UnknownInteraction)
    );
    assert_eq!(permission.decision, PermissionDecision::DenyOnce);

    let question = manager
        .resolve_question(
            &id,
            "initiator",
            QuestionResponse {
                id: id.clone(),
                answers: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert!(!question.applied);
    assert_eq!(
        question.denial_reason,
        Some(ResolutionDenialReason::UnknownInteraction)
    );
}

#[tokio::test]
async fn dm_policy_hook_marks_sensitive_requests_without_weakening_initiator_check() {
    let repo = Arc::new(FakeRepo::default());
    let clock = Arc::new(TestClock::new(BASE_MS));
    let manager = PermissionManager::new(repo.clone())
        .with_clock(clock.clone())
        .with_dm_policy(Arc::new(SensitivePermissionDmPolicy));

    let sensitive = permission_request("p-dm", "turn-dm", PermissionKind::Command, None);
    let view = manager
        .create_permission(sensitive.clone(), "initiator")
        .await
        .unwrap();
    assert!(view.requires_dm);
    assert_eq!(view.delivery, InteractionDelivery::DirectMessage);

    let ordinary = permission_request("p-read", "turn-read", PermissionKind::FileRead, None);
    let view = manager
        .create_permission(ordinary, "initiator")
        .await
        .unwrap();
    assert!(!view.requires_dm);
    assert_eq!(view.delivery, InteractionDelivery::Channel);

    let denied = manager
        .resolve_permission(&sensitive.id, "other", PermissionDecision::AllowOnce, None)
        .await
        .unwrap();
    assert!(!denied.is_allowed());
}

#[tokio::test]
async fn provider_deadline_is_clamped_to_local_default_and_earlier_wins() {
    let repo = Arc::new(FakeRepo::default());
    let clock = Arc::new(TestClock::new(BASE_MS));
    let manager = PermissionManager::new(repo.clone())
        .with_clock(clock.clone())
        .with_default_timeout_secs(50);
    let now = base_time();

    let far_future = permission_request("p-far", "turn-far", PermissionKind::Command, None);
    let far_future = PermissionRequest {
        expires_at: Some(now + Duration::seconds(3_600)),
        ..far_future
    };
    let view = manager
        .create_permission(far_future, "initiator")
        .await
        .unwrap();
    assert_eq!(view.expires_at, Some(now + Duration::seconds(50)));
    let stored = repo.get_row(&InteractionId::new("p-far")).unwrap();
    assert_eq!(stored.expires_at, Some(now + Duration::seconds(50)));

    let earlier = permission_request("p-earlier", "turn-earlier", PermissionKind::Command, None);
    let earlier = PermissionRequest {
        expires_at: Some(now + Duration::seconds(5)),
        ..earlier
    };
    let view = manager
        .create_permission(earlier, "initiator")
        .await
        .unwrap();
    assert_eq!(view.expires_at, Some(now + Duration::seconds(5)));

    let question = question_request("q-far", "turn-q-far");
    let question = QuestionRequest {
        expires_at: Some(now + Duration::seconds(3_600)),
        ..question
    };
    let view = manager
        .create_question(question, "initiator")
        .await
        .unwrap();
    assert_eq!(view.expires_at, Some(now + Duration::seconds(50)));
}

#[tokio::test]
async fn missing_deadline_and_resolving_rows_fail_closed() {
    let repo = Arc::new(FakeRepo::default());
    let clock = Arc::new(TestClock::new(BASE_MS));
    let manager = PermissionManager::new(repo.clone()).with_clock(clock.clone());

    // A legacy row with no local or payload deadline is treated as expired.
    let missing = permission_request("p-missing", "turn-missing", PermissionKind::Command, None);
    let mut row = PendingInteraction {
        id: missing.id.clone(),
        session_id: missing.session_id.clone(),
        agent_session_id: missing.agent_session_id.clone(),
        turn_id: missing.turn_id.clone(),
        provider_id: missing.provider_id.clone(),
        payload: InteractionPayload::Permission(missing.clone()),
        status: InteractionStatus::Pending,
        requested_at: base_time(),
        expires_at: None,
        responded_at: None,
        responder_user_id: None,
        response: None,
    };
    row.requested_at = base_time();
    repo.insert(&row).await.unwrap();
    let resolution = manager
        .resolve_permission(
            &missing.id,
            "initiator",
            PermissionDecision::AllowOnce,
            None,
        )
        .await
        .unwrap();
    assert!(resolution.applied);
    assert!(resolution.is_expired());
    assert!(!resolution.is_allowed());
    assert_eq!(resolution.decision, PermissionDecision::DenyOnce);
    let stored = repo.get_row(&missing.id).unwrap();
    assert_eq!(stored.status, InteractionStatus::Expired);
    assert!(matches!(
        stored.response,
        Some(InteractionResponse::Permission {
            decision: PermissionDecision::DenyOnce,
            ..
        })
    ));

    // Resolving rows are non-terminal: callbacks are rejected, but
    // expire_due still closes them with a default-deny response.
    let mut resolving = permission_request(
        "p-resolving",
        "turn-resolving",
        PermissionKind::Command,
        None,
    );
    resolving.expires_at = Some(base_time() + Duration::seconds(10));
    let mut row = PendingInteraction {
        id: resolving.id.clone(),
        session_id: resolving.session_id.clone(),
        agent_session_id: resolving.agent_session_id.clone(),
        turn_id: resolving.turn_id.clone(),
        provider_id: resolving.provider_id.clone(),
        payload: InteractionPayload::Permission(resolving.clone()),
        status: InteractionStatus::Resolving,
        requested_at: base_time(),
        expires_at: resolving.expires_at,
        responded_at: None,
        responder_user_id: None,
        response: None,
    };
    row.expires_at = resolving.expires_at;
    repo.insert(&row).await.unwrap();

    let rejected = manager
        .resolve_permission(
            &resolving.id,
            "initiator",
            PermissionDecision::AllowOnce,
            None,
        )
        .await
        .unwrap();
    assert!(!rejected.applied);
    assert_eq!(
        rejected.denial_reason,
        Some(ResolutionDenialReason::AlreadyResolved)
    );
    clock.advance_ms(11_000);
    assert_eq!(manager.expire_due().await.unwrap(), 1);
    let stored = repo.get_row(&resolving.id).unwrap();
    assert_eq!(stored.status, InteractionStatus::Expired);
    assert!(matches!(
        &stored.response,
        Some(InteractionResponse::Permission {
            decision: PermissionDecision::DenyOnce,
            provider_option_id: Some(id),
            ..
        }) if id == "prov-deny"
    ));

    // Missing-deadline rows are also closed by expire_due.
    let missing_q = question_request("q-missing", "turn-missing-q");
    let mut row = PendingInteraction {
        id: missing_q.id.clone(),
        session_id: missing_q.session_id.clone(),
        agent_session_id: missing_q.agent_session_id.clone(),
        turn_id: missing_q.turn_id.clone(),
        provider_id: missing_q.provider_id.clone(),
        payload: InteractionPayload::Question(missing_q.clone()),
        status: InteractionStatus::Pending,
        requested_at: base_time(),
        expires_at: None,
        responded_at: None,
        responder_user_id: None,
        response: None,
    };
    row.expires_at = None;
    repo.insert(&row).await.unwrap();
    assert_eq!(manager.expire_due().await.unwrap(), 1);
    let stored = repo.get_row(&missing_q.id).unwrap();
    assert_eq!(stored.status, InteractionStatus::Expired);
    assert!(matches!(
        stored.response,
        Some(InteractionResponse::Cancelled { .. })
    ));
}

#[tokio::test]
async fn allow_once_never_pairs_with_allow_always_provider_option() {
    let repo = Arc::new(FakeRepo::default());
    let clock = Arc::new(TestClock::new(BASE_MS));
    let manager = PermissionManager::new(repo.clone()).with_clock(clock.clone());
    let request = permission_request("p-mix", "turn-mix", PermissionKind::Command, None);
    manager
        .create_permission(request.clone(), "initiator")
        .await
        .unwrap();
    let resolution = manager
        .resolve_permission(
            &request.id,
            "initiator",
            PermissionDecision::AllowOnce,
            Some("prov-always"),
        )
        .await
        .unwrap();
    assert!(!resolution.applied);
    assert!(matches!(
        resolution.denial_reason,
        Some(ResolutionDenialReason::IllegalOption(_))
    ));
    assert_eq!(
        repo.get_row(&request.id).unwrap().status,
        InteractionStatus::Pending
    );
}

#[tokio::test]
async fn transactional_permission_and_question_track_waiting_turn_states() {
    use crate::test_support::TestDurableStore;
    use larkline_contract::ports::durable::{
        DurableTransactionPort, InteractionRepository, TurnRepository,
    };
    use larkline_kernel::domain::Turn;

    let store = Arc::new(TestDurableStore::default());
    let turn = Turn {
        id: TurnId::new("turn-wait"),
        session_id: SessionId::new("session-1"),
        agent_session_id: AgentSessionRecordId::new("agent-session-1"),
        sequence: 1,
        status: TurnStatus::Running,
        idempotency_key: "key-wait".to_string(),
        started_at: None,
        completed_at: None,
        error: None,
    };
    TurnRepository::insert(store.as_ref(), &turn).await.unwrap();
    let transactions: Arc<dyn DurableTransactionPort> = store.clone();
    let manager = PermissionManager::new(store.clone() as Arc<dyn InteractionRepository>)
        .with_transactions(transactions)
        .with_clock(Arc::new(TestClock::new(BASE_MS)));

    let request = permission_request("p-wait", "turn-wait", PermissionKind::Command, None);
    manager
        .create_permission(request.clone(), "initiator")
        .await
        .unwrap();
    assert_eq!(
        TurnRepository::get(store.as_ref(), &turn.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::WaitingForPermission
    );
    let resolution = manager
        .resolve_permission(
            &request.id,
            "initiator",
            PermissionDecision::AllowOnce,
            None,
        )
        .await
        .unwrap();
    assert!(resolution.applied);
    assert_eq!(
        TurnRepository::get(store.as_ref(), &turn.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Running
    );

    let question = question_request("q-wait", "turn-wait");
    manager
        .create_question(question.clone(), "initiator")
        .await
        .unwrap();
    assert_eq!(
        TurnRepository::get(store.as_ref(), &turn.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::WaitingForUserInput
    );
    let cancelled = manager
        .cancel(
            &question.id,
            "test cancellation",
            InteractionSource::Cancellation,
        )
        .await
        .unwrap();
    assert!(cancelled.cancelled);
    assert_eq!(
        TurnRepository::get(store.as_ref(), &turn.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Running
    );
}
