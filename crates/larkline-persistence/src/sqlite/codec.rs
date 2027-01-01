//! Codecs mapping domain enums/timestamps to SQLite TEXT columns.

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value};

use larkline_kernel::domain::agent_event::AgentEvent;
use larkline_kernel::domain::{
    AgentSessionStatus, AgentTransport, InteractionStatus, Resumability, SessionStatus, TurnStatus,
};

use larkline_contract::model::durable::OutboxStatus;
use larkline_contract::ports::repositories::RepositoryError;

pub use larkline_kernel::domain::redaction::{is_sensitive_key, redact_sensitive_text};

/// Placeholder written in place of redacted secret values.
pub const REDACTED: &str = "[REDACTED]";

pub fn fmt_ts(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

pub fn opt_ts(value: Option<DateTime<Utc>>) -> Option<String> {
    value.map(fmt_ts)
}

pub fn parse_ts(value: &str) -> Result<DateTime<Utc>, RepositoryError> {
    DateTime::parse_from_rfc3339(value)
        .map(|parsed| parsed.with_timezone(&Utc))
        .map_err(|err| RepositoryError::new(format!("invalid timestamp `{value}`: {err}")))
}

pub fn parse_opt_ts(value: Option<&str>) -> Result<Option<DateTime<Utc>>, RepositoryError> {
    value.map(parse_ts).transpose()
}

pub fn turn_status_str(status: TurnStatus) -> &'static str {
    match status {
        TurnStatus::Created => "created",
        TurnStatus::Queued => "queued",
        TurnStatus::Starting => "starting",
        TurnStatus::Running => "running",
        TurnStatus::WaitingForPermission => "waiting_for_permission",
        TurnStatus::WaitingForUserInput => "waiting_for_user_input",
        TurnStatus::Cancelling => "cancelling",
        TurnStatus::Completed => "completed",
        TurnStatus::Failed => "failed",
        TurnStatus::Cancelled => "cancelled",
        TurnStatus::Interrupted => "interrupted",
        TurnStatus::Unknown => "unknown",
    }
}

pub fn parse_turn_status(value: &str) -> Result<TurnStatus, RepositoryError> {
    match value {
        "created" => Ok(TurnStatus::Created),
        "queued" => Ok(TurnStatus::Queued),
        "starting" => Ok(TurnStatus::Starting),
        "running" => Ok(TurnStatus::Running),
        "waiting_for_permission" => Ok(TurnStatus::WaitingForPermission),
        "waiting_for_user_input" => Ok(TurnStatus::WaitingForUserInput),
        "cancelling" => Ok(TurnStatus::Cancelling),
        "completed" => Ok(TurnStatus::Completed),
        "failed" => Ok(TurnStatus::Failed),
        "cancelled" => Ok(TurnStatus::Cancelled),
        "interrupted" => Ok(TurnStatus::Interrupted),
        "unknown" => Ok(TurnStatus::Unknown),
        other => Err(RepositoryError::new(format!(
            "unknown turn status `{other}`"
        ))),
    }
}

pub fn agent_transport_str(transport: AgentTransport) -> &'static str {
    transport.as_str()
}

pub fn parse_agent_transport(value: &str) -> Result<AgentTransport, RepositoryError> {
    AgentTransport::parse(value)
        .ok_or_else(|| RepositoryError::new(format!("unknown agent transport `{value}`")))
}

pub fn resumability_str(value: Resumability) -> &'static str {
    match value {
        Resumability::Unknown => "unknown",
        Resumability::Resumable => "resumable",
        Resumability::NotResumable => "not_resumable",
    }
}

pub fn parse_resumability(value: &str) -> Result<Resumability, RepositoryError> {
    match value {
        "unknown" => Ok(Resumability::Unknown),
        "resumable" => Ok(Resumability::Resumable),
        "not_resumable" => Ok(Resumability::NotResumable),
        other => Err(RepositoryError::new(format!(
            "unknown resumability `{other}`"
        ))),
    }
}

pub fn agent_session_status_str(status: AgentSessionStatus) -> &'static str {
    match status {
        AgentSessionStatus::Starting => "starting",
        AgentSessionStatus::Active => "active",
        AgentSessionStatus::Idle => "idle",
        AgentSessionStatus::Closed => "closed",
        AgentSessionStatus::Failed => "failed",
    }
}

pub fn parse_agent_session_status(value: &str) -> Result<AgentSessionStatus, RepositoryError> {
    match value {
        "starting" => Ok(AgentSessionStatus::Starting),
        "active" => Ok(AgentSessionStatus::Active),
        "idle" => Ok(AgentSessionStatus::Idle),
        "closed" => Ok(AgentSessionStatus::Closed),
        "failed" => Ok(AgentSessionStatus::Failed),
        other => Err(RepositoryError::new(format!(
            "unknown agent session status `{other}`"
        ))),
    }
}

pub fn session_status_str(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::Active => "active",
        SessionStatus::Idle => "idle",
        SessionStatus::Closed => "closed",
    }
}

pub fn parse_session_status(value: &str) -> Result<SessionStatus, RepositoryError> {
    match value {
        "active" => Ok(SessionStatus::Active),
        "idle" => Ok(SessionStatus::Idle),
        "closed" => Ok(SessionStatus::Closed),
        other => Err(RepositoryError::new(format!(
            "unknown session status `{other}`"
        ))),
    }
}

pub fn interaction_status_str(status: InteractionStatus) -> &'static str {
    match status {
        InteractionStatus::Pending => "pending",
        InteractionStatus::Resolving => "resolving",
        InteractionStatus::Responded => "responded",
        InteractionStatus::Expired => "expired",
        InteractionStatus::Cancelled => "cancelled",
        InteractionStatus::Failed => "failed",
    }
}

pub fn parse_interaction_status(value: &str) -> Result<InteractionStatus, RepositoryError> {
    match value {
        "pending" => Ok(InteractionStatus::Pending),
        "resolving" => Ok(InteractionStatus::Resolving),
        "responded" => Ok(InteractionStatus::Responded),
        "expired" => Ok(InteractionStatus::Expired),
        "cancelled" => Ok(InteractionStatus::Cancelled),
        "failed" => Ok(InteractionStatus::Failed),
        other => Err(RepositoryError::new(format!(
            "unknown interaction status `{other}`"
        ))),
    }
}

pub fn outbox_status_str(status: OutboxStatus) -> &'static str {
    match status {
        OutboxStatus::Pending => "pending",
        OutboxStatus::Sending => "sending",
        OutboxStatus::Retry => "retry",
        OutboxStatus::Sent => "sent",
        OutboxStatus::DeadLetter => "dead_letter",
    }
}

pub fn parse_outbox_status(value: &str) -> Result<OutboxStatus, RepositoryError> {
    match value {
        "pending" => Ok(OutboxStatus::Pending),
        "sending" => Ok(OutboxStatus::Sending),
        "retry" => Ok(OutboxStatus::Retry),
        "sent" => Ok(OutboxStatus::Sent),
        "dead_letter" => Ok(OutboxStatus::DeadLetter),
        other => Err(RepositoryError::new(format!(
            "unknown outbox status `{other}`"
        ))),
    }
}

pub fn error_json(
    error: Option<&larkline_kernel::domain::AgentError>,
) -> Result<Option<String>, RepositoryError> {
    error
        .map(|error| {
            serde_json::to_string(error)
                .map_err(|err| RepositoryError::new(format!("serialize agent error: {err}")))
        })
        .transpose()
}

/// Event type discriminator stored in `events.event_type` for retention
/// filtering and diagnostics.
pub fn event_type(event: &AgentEvent) -> &'static str {
    match event {
        AgentEvent::SessionStarted => "session_started",
        AgentEvent::SessionResumed => "session_resumed",
        AgentEvent::SessionEnded => "session_ended",
        AgentEvent::TurnStarted => "turn_started",
        AgentEvent::TurnCompleted => "turn_completed",
        AgentEvent::TurnFailed { .. } => "turn_failed",
        AgentEvent::TurnCancelled => "turn_cancelled",
        AgentEvent::MessageStarted { .. } => "message_started",
        AgentEvent::TextDelta { .. } => "text_delta",
        AgentEvent::ThinkingDelta { .. } => "thinking_delta",
        AgentEvent::MessageCompleted { .. } => "message_completed",
        AgentEvent::ToolStarted { .. } => "tool_started",
        AgentEvent::ToolOutput { .. } => "tool_output",
        AgentEvent::ToolCompleted { .. } => "tool_completed",
        AgentEvent::PermissionRequested { .. } => "permission_requested",
        AgentEvent::QuestionRequested { .. } => "question_requested",
        AgentEvent::PlanUpdated { .. } => "plan_updated",
        AgentEvent::DiffUpdated { .. } => "diff_updated",
        AgentEvent::ConfigOptionsUpdated { .. } => "config_options_updated",
        AgentEvent::UsageUpdated { .. } => "usage_updated",
        AgentEvent::Notice { .. } => "notice",
        AgentEvent::SubagentUpdated { .. } => "subagent_updated",
        AgentEvent::Native => "native",
    }
}

/// Return a sanitized `SecretRef` (`source`/`provider`/`id` only) when `value`
/// is a valid reference object pointing at the encrypted keystore.
pub fn sanitize_secret_ref(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let source = object.get("source")?.as_str()?.trim();
    if source.is_empty() {
        return None;
    }
    let mut sanitized = Map::new();
    sanitized.insert("source".to_string(), Value::String(source.to_string()));
    for key in ["provider", "id"] {
        if let Some(entry) = object.get(key) {
            let text = entry.as_str()?;
            sanitized.insert(key.to_string(), Value::String(text.to_string()));
        }
    }
    Some(Value::Object(sanitized))
}

/// Remove secret material from profile config before persisting `config_json`.
///
/// * Any sensitive key (see [`is_sensitive_key`]), including the `secrets`
///   container, is removed unless it holds a valid `SecretRef` object.
/// * Reference objects are reduced to `source`/`provider`/`id` so extra
///   literal fields can never ride along into SQLite.
/// * Nested strings pass through the conservative free-text redactor.
///
/// The encrypted keystore remains the only place that stores actual secrets.
pub fn scrub_secrets(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                let normalized_container = key.eq_ignore_ascii_case("secrets");
                let sensitive = normalized_container || is_sensitive_key(&key);
                if sensitive {
                    if !normalized_container
                        && let Some(entry) = map.get(&key)
                        && let Some(reference) = sanitize_secret_ref(entry)
                    {
                        map.insert(key, reference);
                        continue;
                    }
                    map.remove(&key);
                    continue;
                }
                if let Some(entry) = map.get_mut(&key) {
                    scrub_secrets(entry);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                scrub_secrets(item);
            }
        }
        Value::String(text) => {
            let redacted = redact_sensitive_text(text);
            if redacted != *text {
                *text = redacted;
            }
        }
        _ => {}
    }
}

/// True when `(map, key)` is a Feishu CardKit `standard_icon` identifier
/// (`{"tag": "standard_icon", "token": "details_outlined"}`), which is a public
/// UI icon name rather than an authentication credential.
fn is_cardkit_icon_token(map: &Map<String, Value>, key: &str) -> bool {
    key == "token"
        && map.get("tag").and_then(Value::as_str) == Some("standard_icon")
        && map.get(key).and_then(Value::as_str).is_some_and(|token| {
            !token.is_empty()
                && token.len() <= 64
                && token
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        })
}

/// Recursively redact sensitive keys/values before persisting event or outbox
/// payload JSON. Non-sensitive fields and identifiers are preserved.
pub fn scrub_payload(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                if is_cardkit_icon_token(map, &key) {
                    continue;
                }
                let container = key.eq_ignore_ascii_case("secrets");
                let sensitive = container || is_sensitive_key(&key);
                if sensitive {
                    if !container
                        && let Some(entry) = map.get(&key)
                        && let Some(reference) = sanitize_secret_ref(entry)
                    {
                        map.insert(key, reference);
                        continue;
                    }
                    map.insert(key, Value::String(REDACTED.to_string()));
                    continue;
                }
                if let Some(entry) = map.get_mut(&key) {
                    scrub_payload(entry);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                scrub_payload(item);
            }
        }
        Value::String(text) => {
            let redacted = redact_sensitive_text(text);
            if redacted != *text {
                *text = redacted;
            }
        }
        _ => {}
    }
}
