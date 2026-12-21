//! Durable pending batches.
//!
//! The in-memory queue in [`larkline_core::domain::queue`] is lost when the process exits.
//! A long run can hold messages for up to [`crate::run::RUN_TIMEOUT`], and the
//! service manager restarts a crashed bridge automatically, so a queued
//! message that is never executed is the worst kind of loss: silent.
//!
//! This module writes the queue through to `profiles/<name>/pending.json`
//! after every mutation (enqueue, dequeue, cancel) and restores it when the
//! bridge is built. The file is Rust-only; the TypeScript bridge ignores it.
//!
//! ## Contract
//!
//! * One file per profile, a `scope -> [message]` map. The scope is the same
//!   key used by the sessions/workspaces/queue (`chatId` or
//!   `chatId:threadId`); a restored batch therefore lands in exactly the
//!   conversation that queued it.
//! * Only the fields needed to rebuild the prompt are kept. The normalized
//!   event's `raw`, `content` and `raw_content` fields are stripped before the
//!   message is written: they carry the full platform payload and are not
//!   needed to run the agent.
//! * The file is atomic (temp file + fsync + rename) and mode `0600`, like the
//!   session and callback-nonce stores.
//! * A corrupt, unreadable or future-version file is logged and treated as
//!   empty. Persistence must never stop the bridge from starting.
//! * TTL is measured per message from its first enqueue (`queuedAtMs`), not
//!   from the file's `savedAt`. Re-saving an older message keeps its original
//!   timestamp, so a busy queue cannot keep stale work alive indefinitely.
//!
//! ## Delivery semantics
//!
//! Restoration is **at-most-once**: a batch is removed from the file when the
//! queue takes it for a run, before the agent starts. A crash between the
//! dequeue and the agent's first turn loses that batch rather than replaying
//! it and producing a duplicate answer. This mirrors the user's expectation
//! that a resend is safer than a duplicate turn.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use std::marker::PhantomData;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atomic::write_atomic;

/// Current on-disk format version.
pub const PENDING_FILE_VERSION: u32 = 1;

/// How long a persisted batch is replayed after the last queue mutation.
pub const DEFAULT_PENDING_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// File mode: queued messages may contain conversation text and open ids.
const PENDING_FILE_MODE: u32 = 0o600;

/// Keys removed from a normalized message before it is written.
///
/// `raw` is the whole platform event; `content` / `raw_content` are the
/// platform message body. The bridge only needs `text`, identity, mentions and
/// resource descriptors to rebuild the prompt.
const STRIPPED_MESSAGE_KEYS: [&str; 3] = ["raw", "content", "raw_content"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredMessage {
    queued_at_ms: i64,
    message: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingFile {
    version: u32,
    saved_at_ms: i64,
    #[serde(default)]
    scopes: BTreeMap<String, Vec<StoredMessage>>,
}

/// Result of a load, including counts for the startup log.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PendingLoadStats {
    pub restored: usize,
    pub expired: usize,
    pub invalid: usize,
    /// The file existed but could not be parsed (treated as empty).
    pub corrupt: bool,
}

/// Result of a load: the per-scope batches plus what happened to the rest.
#[derive(Debug)]
pub struct LoadedPending<T> {
    pub scopes: Vec<(String, Vec<T>)>,
    pub stats: PendingLoadStats,
}

impl<T> Default for LoadedPending<T> {
    fn default() -> Self {
        Self {
            scopes: Vec::new(),
            stats: PendingLoadStats::default(),
        }
    }
}

/// File-backed pending queue.
///
/// `queued_at` is tracked per message, not per file: the bridge rewrites the
/// file on every queue mutation, and using the file's `savedAt` would let an
/// old message survive indefinitely while other messages keep the queue busy.
/// The map is shared by clones because the store is small and process-local.
#[derive(Debug)]
pub struct PendingStore<T> {
    path: PathBuf,
    ttl: Duration,
    queued_at: Arc<Mutex<HashMap<String, i64>>>,
    _marker: PhantomData<fn() -> T>,
}

impl<T> Clone for PendingStore<T> {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            ttl: self.ttl,
            queued_at: Arc::clone(&self.queued_at),
            _marker: PhantomData,
        }
    }
}

impl<T> PendingStore<T>
where
    T: Serialize + DeserializeOwned,
{
    /// A store bound to `path` with the default TTL.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            ttl: DEFAULT_PENDING_TTL,
            queued_at: Arc::new(Mutex::new(HashMap::new())),
            _marker: PhantomData,
        }
    }

    /// A store with an explicit TTL. A zero TTL disables expiry.
    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Load and validate the persisted batches.
    ///
    /// A missing file is a fresh install. A corrupt or future-version file is
    /// logged and treated as empty so a bad state file can never block the
    /// bridge from starting.
    pub fn load(&self, now_ms: i64) -> LoadedPending<T> {
        // A previous load's timestamps must not leak into this one; every
        // early return (missing, corrupt, future version) starts clean.
        self.queued_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        let mut loaded = LoadedPending::default();
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return loaded,
            Err(err) => {
                tracing::warn!(
                    path = %self.path.display(),
                    error = %err,
                    "cannot read the pending queue; starting empty"
                );
                loaded.stats.corrupt = true;
                return loaded;
            }
        };
        if bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
            return loaded;
        }
        let file: PendingFile = match serde_json::from_slice(&bytes) {
            Ok(file) => file,
            Err(err) => {
                tracing::warn!(
                    path = %self.path.display(),
                    error = %err,
                    "corrupt pending queue; starting empty"
                );
                loaded.stats.corrupt = true;
                return loaded;
            }
        };
        if file.version > PENDING_FILE_VERSION {
            tracing::warn!(
                path = %self.path.display(),
                version = file.version,
                current = PENDING_FILE_VERSION,
                "pending queue was written by a newer bridge; starting empty"
            );
            loaded.stats.corrupt = true;
            return loaded;
        }
        let ttl_ms = self.ttl.as_millis() as i64;
        let mut timestamps = self
            .queued_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (scope, stored) in file.scopes {
            let mut messages = Vec::with_capacity(stored.len());
            for entry in stored {
                // Older files (or hand-written tests) may omit queuedAtMs;
                // fall back to the file timestamp so they still age out.
                let queued_at = if entry.queued_at_ms > 0 {
                    entry.queued_at_ms
                } else {
                    file.saved_at_ms
                };
                if !self.ttl.is_zero() && queued_at > 0 && now_ms.saturating_sub(queued_at) > ttl_ms
                {
                    loaded.stats.expired += 1;
                    continue;
                }
                let message_id = entry
                    .message
                    .get("message_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                match serde_json::from_value::<T>(entry.message) {
                    Ok(message) => {
                        if let Some(id) = message_id {
                            timestamps.insert(id, queued_at);
                        }
                        messages.push(message);
                    }
                    Err(err) => {
                        loaded.stats.invalid += 1;
                        tracing::warn!(
                            scope,
                            error = %err,
                            "dropping an unreadable pending message"
                        );
                    }
                }
            }
            if messages.is_empty() {
                continue;
            }
            loaded.stats.restored += messages.len();
            loaded.scopes.push((scope, messages));
        }
        loaded
    }

    /// Write the current batches atomically.
    ///
    /// Scopes with no messages are omitted. `now_ms` is written as the file's
    /// `savedAt` and bounds the TTL on the next load.
    pub fn save(&self, scopes: &[(String, Vec<T>)], now_ms: i64) -> Result<(), String> {
        let mut file = PendingFile {
            version: PENDING_FILE_VERSION,
            saved_at_ms: now_ms,
            scopes: BTreeMap::new(),
        };
        let mut timestamps = self
            .queued_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut live_ids = HashSet::new();
        for (scope, messages) in scopes {
            if messages.is_empty() {
                continue;
            }
            let mut stored = Vec::with_capacity(messages.len());
            for message in messages {
                let mut value = serde_json::to_value(message)
                    .map_err(|err| format!("cannot serialize a pending message: {err}"))?;
                let message_id = value
                    .get("message_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let queued_at = message_id
                    .as_ref()
                    .and_then(|id| timestamps.get(id).copied())
                    .unwrap_or(now_ms);
                if let Some(id) = message_id {
                    live_ids.insert(id.clone());
                    timestamps.insert(id, queued_at);
                }
                if let Some(object) = value.as_object_mut() {
                    for key in STRIPPED_MESSAGE_KEYS {
                        object.remove(key);
                    }
                }
                stored.push(StoredMessage {
                    queued_at_ms: queued_at,
                    message: value,
                });
            }
            file.scopes.insert(scope.clone(), stored);
        }
        // Keep only messages still waiting; once a batch is claimed it must
        // not resurrect a stale timestamp on a later enqueue with the same id.
        timestamps.retain(|id, _| live_ids.contains(id));
        let bytes = serde_json::to_vec_pretty(&file)
            .map_err(|err| format!("cannot encode the pending queue: {err}"))?;
        write_atomic(&self.path, &bytes, PENDING_FILE_MODE)
            .map_err(|err| format!("cannot write {}: {err}", self.path.display()))
    }
}
