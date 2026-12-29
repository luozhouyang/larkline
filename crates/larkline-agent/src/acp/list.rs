//! `session/list` discovery for ACP providers.
//!
//! Used as the history source for built-in ACP presets and custom providers.
//! Agents that do not advertise `sessionCapabilities.list` return an empty
//! list instead of failing; handshake/spawn errors surface to the caller.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use larkline_contract::ports::agent::AgentSessionSummary;
use larkline_kernel::domain::{AgentError, ProviderId};

use crate::acp::protocol::{InitializeResponseExt, SessionInfoExt};
use crate::acp::runtime::{AcpLaunchSpec, acp_error_to_agent_error};
use crate::acp_client::{AcpRuntime, AcpServerRequestHandler};

/// Handler that declines any agent-initiated permission/elicitation request
/// while listing sessions (no prompts are sent).
struct ListingRequestHandler;

#[async_trait]
impl AcpServerRequestHandler for ListingRequestHandler {}

const MAX_PAGES: usize = 20;

/// List sessions advertised by an ACP agent for `cwd`.
pub async fn list_acp_sessions(
    spec: &AcpLaunchSpec,
    cwd: &Path,
) -> Result<Vec<AgentSessionSummary>, AgentError> {
    let options = spec.spawn_options(Some(&cwd.to_path_buf()));
    let runtime = AcpRuntime::start(options, Arc::new(ListingRequestHandler))
        .await
        .map_err(acp_error_to_agent_error)?;
    let result = list_pages(&runtime, &spec.provider_id, cwd).await;
    let _ = runtime.close().await;
    result
}

async fn list_pages(
    runtime: &AcpRuntime,
    provider_id: &ProviderId,
    cwd: &Path,
) -> Result<Vec<AgentSessionSummary>, AgentError> {
    let Some(initialize) = runtime.initialize_response() else {
        return Err(AgentError::protocol(
            "ACP agent did not return an initialize response",
        ));
    };
    if !initialize.supports_list() {
        return Ok(Vec::new());
    }
    let mut sessions = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors: BTreeSet<String> = BTreeSet::new();
    for _ in 0..MAX_PAGES {
        let page = runtime
            .list_sessions_page(Some(cwd.to_path_buf()), cursor.clone())
            .await
            .map_err(acp_error_to_agent_error)?;
        for session in &page.sessions {
            if session.is_child_session() {
                continue;
            }
            let id = session.session_id.to_string();
            if sessions
                .iter()
                .any(|existing: &AgentSessionSummary| existing.id == id)
            {
                continue;
            }
            sessions.push(AgentSessionSummary {
                id,
                title: session.title.clone(),
                updated_at: session
                    .updated_at
                    .as_deref()
                    .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                    .map(|value| value.timestamp_millis()),
                source: Some(format!("acp:{provider_id}")),
            });
        }
        let Some(next) = page.next_cursor else {
            break;
        };
        if next.trim().is_empty() || !seen_cursors.insert(next.clone()) {
            break;
        }
        cursor = Some(next);
    }
    sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
    Ok(sessions)
}
