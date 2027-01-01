//! Cohesive state machine managing the live card deck (primary card plus
//! ordered continuation cards) for one agent turn.
//!
//! All live card invariants live here instead of being scattered across
//! parallel `Vec`s in `execution/mod.rs`, `cards.rs`, and `interactions.rs`:
//!
//! * Every successful update atomically records `last_rendered_hash` on the
//!   [`CardSlot`], preventing stale diff caches and `v1 -> v2 -> v1` skips.
//! * Opening new continuation slots stops on the first error (prefix-only
//!   growth), so slot indices can never drift from `cards[1..]`.
//! * Unavailable mid-deck slots trigger suffix rollover so users never read
//!   cards out of order.
//! * Rate-limit errors (`429 / 99991400 / 11232`) activate exponential
//!   cooldown without killing live CardKit streams or hammering fallback
//!   message updates.
//! * Once [`CardDeckSession::pause`] is called, subsequent refreshes (including
//!   after permission callbacks) are gated off automatically.

use std::time::{Duration, Instant};

use larkline_contract::model::durable::CardDeckBinding;
use larkline_contract::model::view_model::ConversationView;
use larkline_contract::ports::platform::{PlatformError, PlatformPort, PlatformStream};
use larkline_kernel::domain::agent_event::AgentEvent;
use larkline_kernel::domain::card::RenderedCard;

use crate::chat::STREAMING_ELEMENT_ID;
use crate::presentation::reply;

use super::cards::{StreamingAnswerTracker, streamed_card_content};

const BASE_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(1);
const MAX_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(16);

/// Routing coordinates for all cards emitted by one turn.
#[derive(Debug, Clone, Copy)]
pub(super) struct DeckRoute<'a> {
    pub scope: &'a str,
    pub chat_id: &'a str,
    pub source_message_id: Option<&'a str>,
}

/// Small placeholder shown on a continuation message that no longer holds any
/// card content after the conversation shrank or rolled over.
pub(super) fn continuation_merged_card(locale: larkline_i18n::Localizer) -> RenderedCard {
    RenderedCard::from_value(serde_json::json!({
        "schema": "2.0",
        "config": { "update_multi": true, "streaming_mode": false },
        "body": {
            "elements": [{
                "tag": "markdown",
                "text_size": "notation",
                "content": locale.t("lark.card.continuation_merged", &[])
            }]
        }
    }))
    .expect("continuation placeholder card must be valid")
}

/// Fast deterministic FNV-1a 64-bit hash of a rendered card JSON payload.
pub(super) fn card_content_hash(card: &RenderedCard) -> u64 {
    let bytes = serde_json::to_vec(card.as_value()).unwrap_or_default();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

enum SlotUpdateOutcome {
    Unchanged,
    Updated,
    RateLimited,
    Unavailable,
    Failed,
}

/// One live message slot in a conversation card deck.
pub(super) struct CardSlot {
    pub message_id: String,
    pub stream: Option<Box<dyn PlatformStream>>,
    last_rendered_hash: Option<u64>,
}

impl CardSlot {
    pub(super) fn from_stream(stream: Box<dyn PlatformStream>, initial_hash: Option<u64>) -> Self {
        let message_id = stream.message_id().to_string();
        Self {
            message_id,
            stream: Some(stream),
            last_rendered_hash: initial_hash,
        }
    }

    pub(super) fn from_message(message_id: String, initial_hash: Option<u64>) -> Self {
        Self {
            message_id,
            stream: None,
            last_rendered_hash: initial_hash,
        }
    }

    fn matches_hash(&self, hash: u64) -> bool {
        self.last_rendered_hash == Some(hash)
    }

    fn record_hash(&mut self, hash: u64) {
        self.last_rendered_hash = Some(hash);
    }

    /// Update this slot in place, preferring its live CardKit stream and
    /// falling back to `update_card_message` only on non-rate-limit stream
    /// errors or closed windows. Always updates `last_rendered_hash` on success.
    async fn apply_update(
        &mut self,
        transport: &dyn PlatformPort,
        card: &RenderedCard,
        hash: u64,
        live: bool,
    ) -> SlotUpdateOutcome {
        if self.matches_hash(hash) {
            return SlotUpdateOutcome::Unchanged;
        }
        if let Some(stream) = self.stream.as_mut()
            && stream.is_live()
        {
            let result = if live {
                stream.set_live_card(card).await
            } else {
                stream.set_card(card).await
            };
            match result {
                Ok(true) => {
                    self.record_hash(hash);
                    return SlotUpdateOutcome::Updated;
                }
                Ok(false) => {
                    tracing::debug!(
                        message_id = %self.message_id,
                        "streaming card window closed; using message updates"
                    );
                }
                Err(error) if error.is_rate_limited() => {
                    tracing::warn!(
                        %error,
                        message_id = %self.message_id,
                        "streaming card update rate limited; deferring without fallback"
                    );
                    return SlotUpdateOutcome::RateLimited;
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        message_id = %self.message_id,
                        "cannot update streaming card; falling back to message updates"
                    );
                }
            }
        }

        match transport.update_card_message(&self.message_id, card).await {
            Ok(()) => {
                self.record_hash(hash);
                SlotUpdateOutcome::Updated
            }
            Err(error) if error.is_rate_limited() => {
                tracing::warn!(
                    %error,
                    message_id = %self.message_id,
                    "card message update rate limited"
                );
                SlotUpdateOutcome::RateLimited
            }
            Err(error) if error.is_target_unavailable() => {
                tracing::warn!(
                    %error,
                    message_id = %self.message_id,
                    "card message target unavailable"
                );
                SlotUpdateOutcome::Unavailable
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    message_id = %self.message_id,
                    "cannot update card message"
                );
                SlotUpdateOutcome::Failed
            }
        }
    }

    async fn finish_stream(&mut self) {
        if let Some(stream) = self.stream.as_mut() {
            let _ = stream.finish("").await;
        }
    }

    /// Retire this slot by rewriting it with `retired` and closing its stream.
    /// Both `Ok(false)` (expired stream) and `Err(_)` fall back to
    /// `update_card_message`.
    async fn retire(&mut self, transport: &dyn PlatformPort, retired: &RenderedCard) {
        let mut retired_via_stream = false;
        if let Some(stream) = self.stream.as_mut()
            && stream.is_live()
        {
            match stream.set_card(retired).await {
                Ok(true) => {
                    let _ = stream.finish("").await;
                    retired_via_stream = true;
                }
                Ok(false) => {
                    tracing::debug!(
                        message_id = %self.message_id,
                        "continuation stream closed before retirement; falling back to message update"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        message_id = %self.message_id,
                        "cannot retire continuation streaming card; falling back to message update"
                    );
                }
            }
        }
        if !retired_via_stream
            && let Err(error) = transport
                .update_card_message(&self.message_id, retired)
                .await
        {
            tracing::warn!(
                %error,
                message_id = %self.message_id,
                "cannot retire continuation card"
            );
        }
    }
}

/// Complete live card deck state owned by one executing turn.
pub(super) struct CardDeckSession {
    primary: Option<CardSlot>,
    continuations: Vec<CardSlot>,
    tracker: StreamingAnswerTracker,
    paused: bool,
    cooldown_until: Option<Instant>,
    consecutive_rate_limits: u32,
}

impl Default for CardDeckSession {
    fn default() -> Self {
        Self::new()
    }
}

impl CardDeckSession {
    pub(super) fn new() -> Self {
        Self {
            primary: None,
            continuations: Vec::new(),
            tracker: StreamingAnswerTracker::new(),
            paused: false,
            cooldown_until: None,
            consecutive_rate_limits: 0,
        }
    }

    #[cfg(test)]
    pub(super) fn with_primary_stream(stream: Box<dyn PlatformStream>) -> Self {
        Self {
            primary: Some(CardSlot::from_stream(stream, None)),
            ..Self::new()
        }
    }

    #[cfg(test)]
    pub(super) fn with_primary_message(message_id: impl Into<String>) -> Self {
        Self {
            primary: Some(CardSlot::from_message(message_id.into(), None)),
            ..Self::new()
        }
    }

    pub(super) fn is_paused(&self) -> bool {
        self.paused
    }

    pub(super) fn primary_message_id(&self) -> Option<&str> {
        self.primary.as_ref().map(|slot| slot.message_id.as_str())
    }

    pub(super) fn continuation_message_ids(&self) -> Vec<String> {
        self.continuations
            .iter()
            .map(|slot| slot.message_id.clone())
            .collect()
    }

    #[cfg(test)]
    pub(super) fn continuation_count(&self) -> usize {
        self.continuations.len()
    }

    #[cfg(test)]
    pub(super) fn has_live_primary_stream(&self) -> bool {
        self.primary
            .as_ref()
            .and_then(|slot| slot.stream.as_ref())
            .is_some_and(|stream| stream.is_live())
    }

    #[cfg(test)]
    pub(super) fn clear_cooldown_for_test(&mut self) {
        self.cooldown_until = None;
    }

    pub(super) fn binding(&self) -> CardDeckBinding {
        CardDeckBinding {
            primary_message_id: self.primary_message_id().map(str::to_owned),
            continuation_message_ids: self.continuation_message_ids(),
            paused: self.paused,
        }
    }

    pub(super) fn observe_event(&mut self, view: &ConversationView, event: &AgentEvent) {
        self.tracker.observe_event(view, event);
    }

    pub(super) fn full_refresh_needed(&self) -> bool {
        self.tracker.full_refresh_needed()
    }

    fn in_cooldown(&self, now: Instant) -> bool {
        self.cooldown_until.is_some_and(|until| until > now)
    }

    fn record_rate_limited(&mut self, now: Instant) {
        self.consecutive_rate_limits = self.consecutive_rate_limits.saturating_add(1);
        let exp = self.consecutive_rate_limits.saturating_sub(1).min(8);
        let delay = BASE_RATE_LIMIT_COOLDOWN
            .saturating_mul(1u32 << exp)
            .min(MAX_RATE_LIMIT_COOLDOWN);
        self.cooldown_until = Some(now + delay);
    }

    fn record_success(&mut self) {
        self.consecutive_rate_limits = 0;
        self.cooldown_until = None;
    }

    /// Open the initial primary progress card (streaming CardKit entity, with
    /// plain card message fallback). Returns `true` if a card was opened.
    pub(super) async fn open(
        &mut self,
        transport: &dyn PlatformPort,
        route: DeckRoute<'_>,
        initial_card: RenderedCard,
    ) -> bool {
        let initial_hash = card_content_hash(&initial_card);
        match reply::start_streaming_card(
            transport,
            route.scope,
            route.chat_id,
            route.source_message_id,
            initial_card.clone(),
            STREAMING_ELEMENT_ID,
        )
        .await
        {
            Ok(stream) => {
                self.primary = Some(CardSlot::from_stream(stream, Some(initial_hash)));
                true
            }
            Err(error) => {
                tracing::warn!(%error, "cannot start streaming card; using message card");
                match reply::send_card(
                    transport,
                    route.scope,
                    route.chat_id,
                    route.source_message_id,
                    &initial_card,
                )
                .await
                {
                    Ok(id) => {
                        self.primary = Some(CardSlot::from_message(id.0, Some(initial_hash)));
                        true
                    }
                    Err(error) => {
                        tracing::warn!(%error, "cannot send initial progress card");
                        false
                    }
                }
            }
        }
    }

    /// Synchronize the live card deck with `cards`.
    ///
    /// Returns `true` when the slot binding (`primary` or `continuations`)
    /// changed and should be persisted for crash recovery.
    pub(super) async fn refresh(
        &mut self,
        transport: &dyn PlatformPort,
        route: DeckRoute<'_>,
        view: &ConversationView,
        cards: &[RenderedCard],
        content_only: bool,
        locale: larkline_i18n::Localizer,
    ) -> bool {
        let now = Instant::now();
        if self.paused || self.in_cooldown(now) {
            return false;
        }
        let Some(first) = cards.first() else {
            return false;
        };
        let Some(primary) = self.primary.as_mut() else {
            return false;
        };

        let single = cards.len() == 1;
        let first_hash = card_content_hash(first);

        // Fast path: element-only text update keeps Feishu's local
        // collapsible-panel expand/collapse state intact.
        if content_only
            && single
            && let Some(content) = streamed_card_content(first)
            && self.tracker.structure_matches(first)
        {
            if self.tracker.last_content() == Some(content.as_str()) {
                return false;
            }
            if let Some(stream) = primary.stream.as_mut()
                && stream.is_live()
            {
                match stream.set_content(&content).await {
                    Ok(true) => {
                        primary.record_hash(first_hash);
                        self.tracker.record_content(content);
                        self.record_success();
                        return false;
                    }
                    Ok(false) => {
                        tracing::debug!(
                            "streaming content update skipped; falling back to a full card"
                        );
                    }
                    Err(error) if error.is_rate_limited() => {
                        tracing::warn!(
                            %error,
                            "streaming content update rate limited; cooling down"
                        );
                        self.record_rate_limited(now);
                        return false;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "cannot update streaming card content");
                    }
                }
            }
        }

        // Full card 0 update (diff-checked inside `CardSlot::apply_update`).
        match primary
            .apply_update(transport, first, first_hash, true)
            .await
        {
            SlotUpdateOutcome::Unchanged => {}
            SlotUpdateOutcome::Updated => self.record_success(),
            SlotUpdateOutcome::RateLimited => {
                self.record_rate_limited(now);
                return false;
            }
            SlotUpdateOutcome::Unavailable | SlotUpdateOutcome::Failed => {
                self.tracker.invalidate();
                return false;
            }
        }

        let binding_changed = self
            .sync_continuations(transport, route, cards, true, locale, now)
            .await;

        if single && self.continuations.is_empty() {
            self.tracker.record_full(view, first);
        } else {
            self.tracker.invalidate();
        }
        binding_changed
    }

    /// Freeze the live deck at the 8.5-minute CardKit safe window.
    ///
    /// Sets `paused = true` immediately so no concurrent or later refresh (such
    /// as after a permission decision) can overwrite the paused snapshot.
    /// Newly overflowed continuation cards are delivered as static cards rather
    /// than creating and immediately closing CardKit streaming entities.
    pub(super) async fn pause(
        &mut self,
        transport: &dyn PlatformPort,
        route: DeckRoute<'_>,
        cards: Option<&[RenderedCard]>,
        locale: larkline_i18n::Localizer,
    ) -> bool {
        self.paused = true;
        self.tracker.invalidate();

        let Some(cards) = cards.filter(|cards| !cards.is_empty()) else {
            self.finish_all_streams().await;
            return true;
        };

        let first = &cards[0];
        let first_hash = card_content_hash(first);
        let mut primary_updated_in_place = false;
        if let Some(primary) = self.primary.as_mut() {
            match primary
                .apply_update(transport, first, first_hash, false)
                .await
            {
                SlotUpdateOutcome::Unchanged | SlotUpdateOutcome::Updated => {
                    primary_updated_in_place = true;
                }
                SlotUpdateOutcome::RateLimited
                | SlotUpdateOutcome::Unavailable
                | SlotUpdateOutcome::Failed => {}
            }
            primary.finish_stream().await;
        }

        if primary_updated_in_place {
            let now = Instant::now();
            self.sync_continuations(transport, route, cards, false, locale, now)
                .await;
            for slot in &mut self.continuations {
                slot.finish_stream().await;
            }
        } else {
            // Primary could not be updated in place: send the entire paused
            // snapshot fresh in strict order rather than updating old
            // continuations positioned above the new first card.
            let _ = reply::send_cards(
                transport,
                route.scope,
                route.chat_id,
                route.source_message_id,
                cards,
            )
            .await;
            for slot in &mut self.continuations {
                slot.finish_stream().await;
            }
        }
        true
    }

    /// Close all live CardKit streams before terminal outbox/fallback handoff
    /// and return the immutable [`CardDeckBinding`] snapshot.
    pub(super) async fn seal_for_final(&mut self) -> CardDeckBinding {
        self.finish_all_streams().await;
        self.binding()
    }

    async fn finish_all_streams(&mut self) {
        if let Some(primary) = self.primary.as_mut() {
            primary.finish_stream().await;
        }
        for slot in &mut self.continuations {
            slot.finish_stream().await;
        }
    }

    async fn sync_continuations(
        &mut self,
        transport: &dyn PlatformPort,
        route: DeckRoute<'_>,
        cards: &[RenderedCard],
        live: bool,
        locale: larkline_i18n::Localizer,
        now: Instant,
    ) -> bool {
        let mut binding_changed = false;
        let needed = cards.len().saturating_sub(1);
        let mut rollover_from: Option<usize> = None;

        for (slot_idx, card) in cards.iter().enumerate().skip(1) {
            let cont_idx = slot_idx - 1;
            let hash = card_content_hash(card);
            if let Some(slot) = self.continuations.get_mut(cont_idx) {
                match slot.apply_update(transport, card, hash, live).await {
                    SlotUpdateOutcome::Unchanged => {}
                    SlotUpdateOutcome::Updated => self.record_success(),
                    SlotUpdateOutcome::RateLimited => {
                        self.record_rate_limited(now);
                        break;
                    }
                    SlotUpdateOutcome::Unavailable => {
                        rollover_from = Some(cont_idx);
                        break;
                    }
                    SlotUpdateOutcome::Failed => {}
                }
            } else {
                match open_continuation_slot(transport, route, card, hash, live).await {
                    Ok(new_slot) => {
                        self.continuations.push(new_slot);
                        self.record_success();
                        binding_changed = true;
                    }
                    Err(error) => {
                        if error.is_rate_limited() {
                            self.record_rate_limited(now);
                        }
                        tracing::warn!(
                            %error,
                            slot = slot_idx,
                            "cannot open continuation card; stopping prefix growth to preserve slot order"
                        );
                        // Prefix-only growth: never skip slot `k` and create `k+1`.
                        break;
                    }
                }
            }
        }

        // Suffix rollover: replace `continuations[from..]` with freshly ordered
        // cards and retire old trailing slots `from + 1..` so reading order stays
        // strictly monotonic in chat.
        if let Some(from) = rollover_from {
            let mut old_tail = self.continuations.split_off(from);
            for (offset, card) in cards.iter().skip(from + 1).enumerate() {
                let hash = card_content_hash(card);
                match open_continuation_slot(transport, route, card, hash, live).await {
                    Ok(new_slot) => {
                        self.continuations.push(new_slot);
                        self.record_success();
                    }
                    Err(error) => {
                        if error.is_rate_limited() {
                            self.record_rate_limited(now);
                        }
                        tracing::warn!(
                            %error,
                            slot = from + 1 + offset,
                            "cannot open replacement continuation card during suffix rollover"
                        );
                        break;
                    }
                }
            }
            if old_tail.len() > 1 {
                let retired = continuation_merged_card(locale);
                for slot in old_tail.iter_mut().skip(1) {
                    slot.retire(transport, &retired).await;
                }
            }
            binding_changed = true;
        } else if self.continuations.len() > needed {
            let retired = continuation_merged_card(locale);
            for slot in self.continuations.iter_mut().skip(needed) {
                slot.retire(transport, &retired).await;
            }
            self.continuations.truncate(needed);
            binding_changed = true;
        }

        binding_changed
    }
}

async fn open_continuation_slot(
    transport: &dyn PlatformPort,
    route: DeckRoute<'_>,
    card: &RenderedCard,
    hash: u64,
    live: bool,
) -> Result<CardSlot, PlatformError> {
    if !live {
        let id = reply::send_card(
            transport,
            route.scope,
            route.chat_id,
            route.source_message_id,
            card,
        )
        .await?;
        return Ok(CardSlot::from_message(id.0, Some(hash)));
    }
    match reply::start_streaming_card(
        transport,
        route.scope,
        route.chat_id,
        route.source_message_id,
        card.clone(),
        STREAMING_ELEMENT_ID,
    )
    .await
    {
        Ok(stream) => Ok(CardSlot::from_stream(stream, Some(hash))),
        Err(error) if error.is_rate_limited() => Err(error),
        Err(error) => {
            tracing::warn!(
                %error,
                "cannot start streaming continuation card; falling back to static message card"
            );
            let id = reply::send_card(
                transport,
                route.scope,
                route.chat_id,
                route.source_message_id,
                card,
            )
            .await?;
            Ok(CardSlot::from_message(id.0, Some(hash)))
        }
    }
}
