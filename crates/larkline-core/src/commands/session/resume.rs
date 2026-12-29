use super::*;

pub(crate) async fn handle_resume(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    args: &str,
) -> CommandOutcome {
    match parse_resume(args) {
        ResumeCommand::Use { session_id } => apply_resume(bridge, message, &session_id).await,
        ResumeCommand::List { limit } => list_resume(bridge, message, limit, 1).await,
        ResumeCommand::Page { limit, page } => list_resume(bridge, message, limit, page).await,
        ResumeCommand::Search { query } => {
            list_resume_filtered(bridge, message, 5, 1, Some(query.as_str())).await
        }
    }
}

async fn resume_in_scope(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    raw_session_id: &str,
    locale: larkline_i18n::Localizer,
) -> Result<(String, String), String> {
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let agent = effective.agent;
    let session_id = normalize_session_id_localized(raw_session_id, locale)?;
    let cwd = effective.cwd.to_string_lossy().into_owned();
    if let Err(err) = crate::chat::validate_cd_target_with_locale(&cwd, locale) {
        return Err(larkline_i18n::tr!(
            locale,
            "commands.session.resume.cwd_unavailable",
            err = err
        ));
    }
    bridge.interrupt_scope(scope);
    bridge.bump_scope_generation(scope);
    bridge
        .sessions
        .set_agent(scope, agent, &session_id, &cwd)
        .await
        .map_err(|err| {
            larkline_i18n::tr!(locale, "commands.session.resume.save_failed", err = err)
        })?;
    Ok((session_id, cwd))
}

pub(crate) async fn apply_resume(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    raw_session_id: &str,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    match resume_in_scope(bridge, &scope, raw_session_id, locale).await {
        Ok((session_id, cwd)) => CommandOutcome::applied(
            locale.t(crate::commands::RESUME_APPLIED_KEY, &[]),
            CommandEffect::SessionResumed {
                scope,
                session_id,
                cwd,
            },
        ),
        Err(message) => CommandOutcome::reply(message),
    }
}

pub(crate) async fn handle_sessions(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    list_resume(bridge, message, 5, 1).await
}

pub(crate) async fn handle_continue(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let effective = bridge.resolve_effective_settings(&scope, false).await;
    let cwd = effective.cwd.to_string_lossy().into_owned();
    let entries = bridge.sessions.entries().await.unwrap_or_default();
    let current = entries
        .get(&scope)
        .and_then(|entry| entry.resume_for_agent(effective.agent, &cwd))
        .map(str::to_string);
    let session_id = if let Some(current) = current {
        Some(current)
    } else {
        let mut foreign = std::collections::BTreeSet::new();
        for (entry_scope, entry) in &entries {
            if entry_scope == &scope {
                continue;
            }
            if let Some(session_id) = entry.resume_for_agent(effective.agent, &cwd) {
                foreign.insert(session_id.to_string());
            }
            for slot in entry.agent_sessions.values() {
                foreign.insert(slot.session_id.clone());
            }
        }
        match bridge
            .agent_registry()
            .list_sessions(effective.agent, Path::new(&cwd))
            .await
        {
            Ok(mut sessions) => {
                sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
                sessions
                    .into_iter()
                    .map(|session| session.id)
                    .find(|id| !foreign.contains(id))
            }
            Err(error)
                if error.kind == Some(larkline_kernel::domain::AgentErrorKind::Unsupported) =>
            {
                None
            }
            Err(error) => {
                return CommandOutcome::reply(larkline_i18n::tr!(
                    locale,
                    "commands.session.resume.history_failed",
                    err = error
                ));
            }
        }
    };
    let Some(session_id) = session_id else {
        return CommandOutcome::reply(locale.t("commands.session.resume.no_recent", &[]));
    };
    apply_resume(bridge, message, &session_id).await
}

#[derive(Debug, Clone)]
struct ResumeCatalogEntry {
    id: String,
    title: Option<String>,
    updated_at: Option<i64>,
    sources: Vec<String>,
    scope: Option<String>,
    cwd: Option<String>,
}

impl ResumeCatalogEntry {
    fn new(id: String, title: Option<String>, updated_at: Option<i64>, source: &str) -> Self {
        Self {
            id,
            title,
            updated_at,
            sources: vec![source.to_string()],
            scope: None,
            cwd: None,
        }
    }

    fn with_scope(mut self, scope: String) -> Self {
        self.scope = Some(scope);
        self
    }

    fn with_cwd(mut self, cwd: String) -> Self {
        self.cwd = Some(cwd);
        self
    }

    fn merge(&mut self, other: ResumeCatalogEntry) {
        if self
            .title
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
            && other
                .title
                .as_deref()
                .is_some_and(|title| !title.trim().is_empty())
        {
            self.title = other.title;
        }
        self.updated_at = match (self.updated_at, other.updated_at) {
            (Some(left), Some(right)) => Some(left.max(right)),
            (Some(left), None) => Some(left),
            (None, Some(right)) => Some(right),
            (None, None) => None,
        };
        for source in other.sources {
            if !self.sources.iter().any(|existing| existing == &source) {
                self.sources.push(source);
            }
        }
        if self.scope.is_none() {
            self.scope = other.scope;
        }
        if self.cwd.is_none() {
            self.cwd = other.cwd;
        }
    }

    fn source_label(&self) -> String {
        if self.sources.is_empty() {
            "unknown".to_string()
        } else {
            self.sources.join("+")
        }
    }

    fn matches_query(&self, query: &str) -> bool {
        let query = query.trim().to_ascii_lowercase();
        if query.is_empty() {
            return true;
        }
        [
            Some(self.id.as_str()),
            self.title.as_deref(),
            self.scope.as_deref(),
            self.cwd.as_deref(),
            Some(self.source_label().as_str()),
        ]
        .into_iter()
        .flatten()
        .any(|value| value.to_ascii_lowercase().contains(&query))
    }
}

async fn local_catalog_entries(
    bridge: &Arc<CoreRuntime>,
    agent: ProviderId,
    cwd: &str,
) -> Vec<ResumeCatalogEntry> {
    let entries = bridge.sessions.entries().await.unwrap_or_default();
    entries
        .into_iter()
        .filter_map(|(scope, entry)| {
            let session_id = entry.resume_for_agent(agent, cwd)?.to_string();
            Some(
                ResumeCatalogEntry::new(
                    session_id,
                    entry.title.clone(),
                    Some(i64::try_from(entry.updated_at).unwrap_or(i64::MAX)),
                    "local",
                )
                .with_scope(scope)
                .with_cwd(cwd.to_string()),
            )
        })
        .collect()
}

fn merge_catalog_entries(
    catalog: &mut std::collections::BTreeMap<String, ResumeCatalogEntry>,
    incoming: impl IntoIterator<Item = ResumeCatalogEntry>,
) {
    for entry in incoming {
        match catalog.get_mut(&entry.id) {
            Some(existing) => existing.merge(entry),
            None => {
                catalog.insert(entry.id.clone(), entry);
            }
        }
    }
}

fn resume_callback_value(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    action: &str,
    extra: serde_json::Value,
) -> serde_json::Value {
    let mut value = serde_json::json!({
        "__bridge_cb": true,
        "action": action,
        "scope": scope,
        "token": bridge.tokens.sign(scope, action),
    });
    if let (Some(target), Some(extra)) = (value.as_object_mut(), extra.as_object()) {
        for (key, item) in extra {
            target.insert(key.clone(), item.clone());
        }
    }
    value
}

struct ResumeButtonsContext<'a> {
    scope: &'a str,
    page: usize,
    limit: usize,
    has_next: bool,
    session_ids: &'a [String],
    query: Option<&'a str>,
    locale: larkline_i18n::Localizer,
}

fn resume_buttons(
    bridge: &Arc<CoreRuntime>,
    context: ResumeButtonsContext<'_>,
) -> Vec<larkline_contract::presentation::cards::PanelCardButton> {
    let ResumeButtonsContext {
        scope,
        page,
        limit,
        has_next,
        session_ids,
        query,
        locale,
    } = context;
    use larkline_contract::presentation::cards::PanelCardButton;
    let page_extra = |page: usize| {
        let mut value = serde_json::json!({ "page": page, "limit": limit });
        if let Some(query) = query.filter(|query| !query.trim().is_empty()) {
            value["query"] = serde_json::Value::String(query.trim().to_string());
        }
        value
    };
    let mut buttons = Vec::new();
    if page > 1 {
        buttons.push(PanelCardButton::new(
            locale.t("commands.session.resume.button_prev_page", &[]),
            resume_callback_value(bridge, scope, "resume_page", page_extra(page - 1)),
            "default",
        ));
    }
    if has_next {
        buttons.push(PanelCardButton::new(
            locale.t("commands.session.resume.button_next_page", &[]),
            resume_callback_value(bridge, scope, "resume_page", page_extra(page + 1)),
            "default",
        ));
    }
    for session_id in session_ids.iter().take(limit) {
        let label = if session_id.chars().count() > 12 {
            larkline_i18n::tr!(
                locale,
                "commands.session.resume.button_restore_short",
                id = session_id.chars().take(8).collect::<String>()
            )
        } else {
            larkline_i18n::tr!(
                locale,
                "commands.session.resume.button_restore",
                id = session_id
            )
        };
        buttons.push(PanelCardButton::new(
            label,
            resume_callback_value(
                bridge,
                scope,
                "resume_use",
                serde_json::json!({ "session_id": session_id }),
            ),
            "primary",
        ));
    }
    buttons
}

fn render_resume_card(
    bridge: &Arc<CoreRuntime>,
    reply: &str,
    buttons: &[larkline_contract::presentation::cards::PanelCardButton],
    locale: larkline_i18n::Localizer,
) -> larkline_kernel::domain::card::RenderedCard {
    bridge
        .cards
        .panel_card(&larkline_contract::presentation::cards::PanelCardInput {
            locale,
            title: &locale.t("commands.session.resume.card_title", &[]),
            markdown: reply,
            buttons,
        })
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn build_resume_page_filtered(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    limit: usize,
    page: usize,
    query: Option<&str>,
) -> (
    String,
    Vec<larkline_contract::presentation::cards::PanelCardButton>,
) {
    let locale = bridge.localizer_for_scope(scope).await;
    build_resume_page_filtered_with_locale(bridge, scope, limit, page, query, locale).await
}

async fn build_resume_page_filtered_with_locale(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    limit: usize,
    page: usize,
    query: Option<&str>,
    locale: larkline_i18n::Localizer,
) -> (
    String,
    Vec<larkline_contract::presentation::cards::PanelCardButton>,
) {
    let effective = bridge.resolve_effective_settings(scope, false).await;
    let agent = effective.agent;
    let cwd = effective.cwd.to_string_lossy().into_owned();
    let local_entries = local_catalog_entries(bridge, agent, &cwd).await;
    let local_total = local_entries.len();
    let mut merged = std::collections::BTreeMap::<String, ResumeCatalogEntry>::new();
    merge_catalog_entries(&mut merged, local_entries);
    let history_error = match bridge
        .agent_registry()
        .list_sessions(agent, Path::new(&cwd))
        .await
    {
        Ok(candidates) => {
            merge_catalog_entries(
                &mut merged,
                candidates.into_iter().map(|session| {
                    let source = session
                        .source
                        .filter(|source| !source.trim().is_empty())
                        .unwrap_or_else(|| "native".to_string());
                    ResumeCatalogEntry::new(session.id, session.title, session.updated_at, &source)
                }),
            );
            None
        }
        Err(err) => Some(err),
    };
    let current = bridge
        .sessions
        .raw(scope)
        .await
        .ok()
        .flatten()
        .filter(|entry| entry.agent_id == Some(agent) && entry.cwd.as_deref() == Some(cwd.as_str()))
        .and_then(|entry| entry.session_id);
    let current = match current {
        Some(id) => format!("`{}…`", id.chars().take(8).collect::<String>()),
        None => locale.t("commands.session.resume.none_current", &[]),
    };
    let mut lines = vec![
        locale.t("commands.session.resume.heading", &[]),
        larkline_i18n::tr!(
            locale,
            "commands.session.resume.current_agent",
            agent = agent.display_name()
        ),
        larkline_i18n::tr!(locale, "commands.session.resume.current_cwd", cwd = cwd),
        larkline_i18n::tr!(
            locale,
            "commands.session.resume.current_session",
            current = current
        ),
    ];
    if let Some(query) = query.filter(|query| !query.trim().is_empty()) {
        lines.push(larkline_i18n::tr!(
            locale,
            "commands.session.resume.search",
            query = query.trim()
        ));
    }
    let mut entries: Vec<ResumeCatalogEntry> = merged
        .into_values()
        .filter(|entry| query.is_none_or(|query| entry.matches_query(query)))
        .collect();
    entries.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    let total = entries.len();
    let skip = page.saturating_sub(1).saturating_mul(limit);
    let page_items: Vec<_> = entries.into_iter().skip(skip).take(limit).collect();
    let mut page_session_ids = Vec::new();
    if page_items.is_empty() {
        if page > 1 {
            lines.push(locale.t("commands.session.resume.no_more", &[]));
        } else if local_total > 0 {
            lines.push(locale.t("commands.session.resume.local_no_match", &[]));
        } else {
            lines.push(locale.t("commands.session.resume.no_recent", &[]));
        }
    } else {
        lines.push(larkline_i18n::tr!(
            locale,
            "commands.session.resume.recent",
            count = page_items.len(),
            page = page
        ));
        for (index, session) in page_items.into_iter().enumerate() {
            let title = session
                .title
                .as_deref()
                .map(sanitize_session_title)
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| locale.t("commands.session.resume.untitled", &[]));
            let updated = session
                .updated_at
                .map(|millis| format_session_time(millis, locale))
                .unwrap_or_else(|| locale.t("commands.session.resume.time_unknown", &[]));
            let mut line = format!(
                "{}. `{}` — {title} · {updated} · [{}]",
                index + 1,
                session.id,
                session.source_label()
            );
            if let Some(scope_id) = session.scope.as_deref() {
                line.push_str(&format!(" · `{scope_id}`"));
            }
            lines.push(line);
            page_session_ids.push(session.id);
        }
    }
    if local_total > 0 {
        lines.push(larkline_i18n::tr!(
            locale,
            "commands.session.resume.local_summary",
            local_total = local_total
        ));
    }
    if let Some(err) = history_error {
        if err.kind == Some(larkline_kernel::domain::error::AgentErrorKind::Unsupported) {
            lines.push(larkline_i18n::tr!(
                locale,
                "commands.session.resume.history_unsupported",
                err = err
            ));
        } else {
            lines.push(larkline_i18n::tr!(
                locale,
                "commands.session.resume.history_failed",
                err = err
            ));
        }
    }
    let has_next = page.saturating_mul(limit) < total;
    let total_pages = if total == 0 { 1 } else { total.div_ceil(limit) };
    let buttons = resume_buttons(
        bridge,
        ResumeButtonsContext {
            scope,
            page,
            limit,
            has_next,
            session_ids: &page_session_ids,
            query,
            locale,
        },
    );
    lines.push(larkline_i18n::tr!(
        locale,
        "commands.session.resume.page_footer",
        page = page,
        total_pages = total_pages,
        next_page = page + 1
    ));
    (lines.join("\n"), buttons)
}

fn resume_list_outcome(
    bridge: &Arc<CoreRuntime>,
    reply: String,
    buttons: Vec<larkline_contract::presentation::cards::PanelCardButton>,
    locale: larkline_i18n::Localizer,
) -> CommandOutcome {
    let card = render_resume_card(bridge, &reply, &buttons, locale);
    CommandOutcome::reply(reply).with_card(card)
}

pub(crate) async fn list_resume(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    limit: usize,
    page: usize,
) -> CommandOutcome {
    list_resume_filtered(bridge, message, limit, page, None).await
}

async fn list_resume_filtered(
    bridge: &Arc<CoreRuntime>,
    message: &InboundMessage,
    limit: usize,
    page: usize,
    query: Option<&str>,
) -> CommandOutcome {
    let scope = scope_key(message);
    let locale = bridge.localizer_for_scope(&scope).await;
    let (reply, buttons) =
        build_resume_page_filtered_with_locale(bridge, &scope, limit, page, query, locale).await;
    resume_list_outcome(bridge, reply, buttons, locale)
}

pub(crate) async fn handle_resume_card_action(
    bridge: &Arc<CoreRuntime>,
    scope: &str,
    action: &str,
    value: &serde_json::Map<String, serde_json::Value>,
    _card_context: Option<&larkline_contract::model::action::CardActionContext>,
) -> Option<String> {
    let locale = bridge.localizer_for_scope(scope).await;
    match action {
        "resume_page" => {
            let page = value
                .get("page")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1)
                .max(1) as usize;
            Some(larkline_i18n::tr!(
                locale,
                "commands.session.resume.page_loaded",
                page = page
            ))
        }
        "resume_use" => {
            let session_id = value
                .get("session_id")
                .and_then(serde_json::Value::as_str)?;
            match resume_in_scope(bridge, scope, session_id, locale).await {
                Ok((session_id, _cwd)) => Some(larkline_i18n::tr!(
                    locale,
                    "commands.session.resume.restored",
                    session_id = session_id
                )),
                Err(error) => Some(error),
            }
        }
        _ => None,
    }
}

impl CoreRuntime {
    /// Follow-up card for `/resume` pagination and selection callbacks.
    /// The CLI includes this card in the Feishu callback ACK so the list updates
    /// reliably in both private chats and groups.
    pub async fn followup_card_for_resume_callback(
        self: &Arc<Self>,
        action: &larkline_contract::model::action::CardActionEvent,
    ) -> Option<larkline_kernel::domain::card::RenderedCard> {
        let value = action.action.value.as_object()?;
        if value
            .get(larkline_contract::ports::callback::BRIDGE_CALLBACK_MARKER)
            .and_then(serde_json::Value::as_bool)
            != Some(true)
        {
            return None;
        }
        let action_name = value.get("action").and_then(serde_json::Value::as_str)?;
        if action_name != "resume_page" && action_name != "resume_use" {
            return None;
        }
        let scope = value.get("scope").and_then(serde_json::Value::as_str)?;
        if let Some(clicked_chat) = action
            .card_context
            .as_ref()
            .and_then(|context| context.open_chat_id.as_deref())
            .filter(|chat| !chat.is_empty())
            && !crate::chat::scope_belongs_to_chat(scope, clicked_chat)
        {
            return None;
        }
        let token = value.get("token").and_then(serde_json::Value::as_str)?;
        if !self.tokens.verify(scope, action_name, token) {
            return None;
        }
        let locale = self.localizer_for_scope(scope).await;
        match action_name {
            "resume_page" => {
                let page = value
                    .get("page")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(1)
                    .max(1) as usize;
                let limit = value
                    .get("limit")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(5)
                    .clamp(1, 20) as usize;
                let query = value.get("query").and_then(serde_json::Value::as_str);
                let (reply, buttons) =
                    build_resume_page_filtered_with_locale(self, scope, limit, page, query, locale)
                        .await;
                Some(render_resume_card(self, &reply, &buttons, locale))
            }
            "resume_use" => {
                let session_id = normalize_session_id_localized(
                    value
                        .get("session_id")
                        .and_then(serde_json::Value::as_str)?,
                    locale,
                )
                .ok()?;
                let effective = self.resolve_effective_settings(scope, false).await;
                let cwd = effective.cwd.to_string_lossy().into_owned();
                let bound = self
                    .sessions
                    .raw(scope)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|entry| {
                        entry
                            .resume_for_agent(effective.agent, &cwd)
                            .map(str::to_string)
                    });
                if bound.as_deref() != Some(session_id.as_str()) {
                    return None;
                }
                let reply = larkline_i18n::tr!(
                    locale,
                    "commands.session.resume.restored_card",
                    session_id = session_id,
                    agent = effective.agent.display_name(),
                    cwd = cwd
                );
                Some(render_resume_card(self, &reply, &[], locale))
            }
            _ => None,
        }
    }
}

pub(crate) fn sanitize_session_title(title: &str) -> String {
    let collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
    larkline_kernel::domain::text::truncate_chars(
        &larkline_kernel::domain::text::mask_emails(&collapsed),
        80,
    )
}

pub(crate) fn format_session_time(millis: i64, locale: larkline_i18n::Localizer) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|timestamp| {
            timestamp
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| locale.t("commands.session.resume.time_unknown", &[]))
}

// ---------------------------------------------------------------------------
// /timeout
// ---------------------------------------------------------------------------

/// Parsed `/resume` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeCommand {
    /// List recent sessions. The port cannot list history, but the limit is
    /// still parsed so `/resume 3` behaves like the TS list form.
    List { limit: usize },
    /// List one page of the local catalog.
    Page { limit: usize, page: usize },
    /// Search the merged session catalog by id, title, source, scope or cwd.
    Search { query: String },
    /// Apply a known session id.
    Use { session_id: String },
}

/// Pure `/resume` parser.
///
/// TS only applies a session for `/resume use <nonce>`; the Rust port also
/// accepts `/resume <session-id>` because that is the documented recovery path
/// here. Numeric arguments keep the TS list semantics (1-20, else 5).
pub fn parse_resume(args: &str) -> ResumeCommand {
    let mut parts = args.split_whitespace();
    let sub = parts.next().unwrap_or_default();
    let rest = parts.collect::<Vec<_>>().join(" ");
    if sub == "page" {
        let page = rest
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|page| *page > 0)
            .unwrap_or(1);
        return ResumeCommand::Page { limit: 5, page };
    }
    if sub == "search" {
        let query = rest.trim();
        if query.is_empty() {
            return ResumeCommand::List { limit: 5 };
        }
        return ResumeCommand::Search {
            query: query.to_string(),
        };
    }
    if sub == "use" {
        if !rest.trim().is_empty() {
            return ResumeCommand::Use {
                session_id: rest.trim().to_string(),
            };
        }
        return ResumeCommand::List { limit: 5 };
    }
    if sub == "list" {
        let limit = rest
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|limit| (1..=20).contains(limit))
            .unwrap_or(5);
        return ResumeCommand::List { limit };
    }
    match sub.parse::<u32>() {
        Ok(n) if (1..=20).contains(&n) => ResumeCommand::List { limit: n as usize },
        Ok(_) => ResumeCommand::List { limit: 5 },
        Err(_) if !sub.is_empty() => ResumeCommand::Use {
            session_id: sub.to_string(),
        },
        Err(_) => ResumeCommand::List { limit: 5 },
    }
}
pub fn normalize_session_id(raw: &str) -> Result<String, String> {
    normalize_session_id_localized(raw, larkline_i18n::Localizer::zh())
}

pub fn normalize_session_id_localized(
    raw: &str,
    locale: larkline_i18n::Localizer,
) -> Result<String, String> {
    let id = raw.trim();
    if id.is_empty() {
        return Err(locale.t("commands.session.resume.use_usage", &[]));
    }
    if id.chars().count() > 256
        || id.starts_with('-')
        || id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(larkline_i18n::tr!(
            locale,
            "commands.session.resume.invalid_id",
            id = id
        ));
    }
    Ok(id.to_string())
}
