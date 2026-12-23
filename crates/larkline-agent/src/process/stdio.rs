//! Stdio handling for supervised child processes.
//!
//! `stdout` is reserved for the provider protocol and read through a bounded
//! [`ProtocolLineReader`]. `stderr` is drained concurrently into a bounded,
//! redacted ring buffer ([`StderrBuffer`]) so noisy child processes can never
//! block on a full pipe or leak credentials into diagnostics.

use std::cmp::Reverse;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::ChildStdout;
use tokio::task::JoinHandle;

use larkline_kernel::domain::{AgentError, AgentErrorKind};

/// Configuration for the bounded stderr ring buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StderrConfig {
    /// Maximum number of bytes retained across buffered lines.
    pub max_bytes: usize,
    /// Maximum characters per line before truncation.
    pub max_line_chars: usize,
    /// Whether sensitive fields/values are redacted.
    pub redact: bool,
    /// Extra literal secret values to redact (for example resolved tokens).
    pub extra_secrets: Vec<String>,
    /// Replacement used for redacted values.
    pub placeholder: String,
}

impl Default for StderrConfig {
    fn default() -> Self {
        Self {
            max_bytes: 16 * 1024,
            max_line_chars: 512,
            redact: true,
            extra_secrets: Vec::new(),
            placeholder: "***".into(),
        }
    }
}

impl StderrConfig {
    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes.max(1);
        self
    }

    pub fn with_max_line_chars(mut self, max_line_chars: usize) -> Self {
        self.max_line_chars = max_line_chars.max(1);
        self
    }

    pub fn with_secrets<I, S>(mut self, secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.extra_secrets = secrets.into_iter().map(Into::into).collect();
        self
    }
}

/// Point-in-time view of captured stderr.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StderrSnapshot {
    pub text: String,
    pub truncated: bool,
    pub dropped_bytes: u64,
    pub total_bytes: u64,
}

impl StderrSnapshot {
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

/// Sensitive-value redactor used for stderr and diagnostic logs.
#[derive(Debug, Clone)]
pub struct Redactor {
    secrets: Vec<String>,
    placeholder: String,
}

impl Default for Redactor {
    fn default() -> Self {
        Self::new(std::iter::empty::<String>())
    }
}

impl Redactor {
    pub fn new<I, S>(secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            secrets: clean_secrets(secrets),
            placeholder: "***".into(),
        }
    }

    pub fn with_placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = placeholder.into();
        self
    }

    pub fn add_secret(&mut self, secret: impl Into<String>) {
        let secret = secret.into();
        if secret.is_empty() || self.secrets.contains(&secret) {
            return;
        }
        self.secrets.push(secret);
        self.secrets.sort_by_key(|secret| Reverse(secret.len()));
    }

    pub fn redact(&self, input: &str) -> String {
        let mut output = input.to_string();
        for secret in &self.secrets {
            if !secret.is_empty() {
                output = output.replace(secret, &self.placeholder);
            }
        }
        let output = redact_bearer_tokens(&output, &self.placeholder);
        redact_key_values(&output, &self.placeholder)
    }
}

fn clean_secrets<I, S>(secrets: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut secrets: Vec<String> = secrets
        .into_iter()
        .map(Into::into)
        .filter(|secret| !secret.is_empty())
        .collect();
    secrets.sort_by_key(|secret| Reverse(secret.len()));
    secrets.dedup();
    secrets
}

/// Redact sensitive values from a free-form line using the default redactor.
pub fn redact_sensitive(input: &str) -> String {
    Redactor::default().redact(input)
}

/// Redact then truncate a diagnostic line to `max_chars` characters.
pub fn redact_for_log(input: &str, max_chars: usize) -> String {
    let redacted = redact_sensitive(input);
    truncate_stderr_line(&redacted, max_chars).0
}

/// Recursively redact sensitive fields and embedded secrets in a JSON value
/// before it is surfaced in errors or logs.
pub fn redact_json_value(value: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, item) in map {
                if is_sensitive_key(key) {
                    out.insert(key.clone(), Value::String("***".to_string()));
                } else {
                    out.insert(key.clone(), redact_json_value(item));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_json_value).collect()),
        Value::String(text) => Value::String(redact_sensitive(text)),
        other => other.clone(),
    }
}

/// Serialize a redacted JSON value into a bounded log snippet.
pub fn redact_json_for_log(value: &serde_json::Value, max_chars: usize) -> String {
    let redacted = redact_json_value(value);
    redact_for_log(&redacted.to_string(), max_chars)
}

/// Whether a key/attribute name looks like it carries a credential.
pub fn is_sensitive_key(key: &str) -> bool {
    let normalized = key
        .trim()
        .trim_matches(|ch| ch == '"' || ch == '\'')
        .to_ascii_lowercase()
        .replace(['-', '.'], "_");
    if normalized.is_empty() {
        return false;
    }
    let compact: String = normalized
        .chars()
        .filter(|ch| *ch != '_' && *ch != ' ')
        .collect();
    matches!(
        normalized.as_str(),
        "authorization"
            | "proxy_authorization"
            | "cookie"
            | "set_cookie"
            | "password"
            | "passwd"
            | "secret"
            | "token"
            | "api_key"
            | "apikey"
            | "access_key"
            | "secret_key"
            | "private_key"
            | "client_secret"
            | "app_secret"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "auth_token"
            | "session_token"
            | "bearer"
            | "x_api_key"
    ) || compact.ends_with("token")
        || compact.ends_with("secret")
        || compact.ends_with("password")
        || compact.ends_with("passwd")
        || compact.ends_with("apikey")
        || compact.ends_with("accesskey")
        || compact.ends_with("secretkey")
        || compact.ends_with("privatekey")
        || compact.ends_with("credential")
        || compact.starts_with("secret")
        || compact.starts_with("token")
}

/// A bounded, redacted stderr ring buffer.
#[derive(Debug)]
pub struct StderrBuffer {
    config: StderrConfig,
    redactor: Redactor,
    lines: VecDeque<String>,
    byte_len: usize,
    total_bytes: u64,
    dropped_bytes: u64,
    truncated: bool,
}

impl StderrBuffer {
    pub fn new(config: StderrConfig) -> Self {
        let placeholder = config.placeholder.clone();
        let redactor = if config.redact {
            Redactor::new(config.extra_secrets.iter().cloned()).with_placeholder(placeholder)
        } else {
            Redactor::new(std::iter::empty::<String>()).with_placeholder(placeholder)
        };
        Self {
            config,
            redactor,
            lines: VecDeque::new(),
            byte_len: 0,
            total_bytes: 0,
            dropped_bytes: 0,
            truncated: false,
        }
    }

    pub fn config(&self) -> &StderrConfig {
        &self.config
    }

    /// Push one complete log line (without the trailing newline).
    pub fn push_line(&mut self, raw: &str) {
        let max_bytes = self.config.max_bytes.max(1);
        let max_chars = self.config.max_line_chars.max(1);
        self.total_bytes = self.total_bytes.saturating_add(raw.len() as u64);

        let processed = if self.config.redact {
            self.redactor.redact(raw)
        } else {
            raw.to_string()
        };

        let (mut line, line_truncated) = truncate_stderr_line(&processed, max_chars);
        if line_truncated {
            self.truncated = true;
        }

        if line.len() > max_bytes {
            let mut start = line.len() - max_bytes;
            while start < line.len() && !line.is_char_boundary(start) {
                start += 1;
            }
            self.dropped_bytes = self.dropped_bytes.saturating_add(start as u64);
            self.truncated = true;
            line = line[start..].to_string();
        }

        let added = line.len() + usize::from(!self.lines.is_empty());
        self.lines.push_back(line);
        self.byte_len += added;

        while self.byte_len > max_bytes && self.lines.len() > 1 {
            if let Some(removed) = self.lines.pop_front() {
                self.byte_len = self
                    .byte_len
                    .saturating_sub(removed.len() + usize::from(!self.lines.is_empty()));
                self.dropped_bytes = self.dropped_bytes.saturating_add(removed.len() as u64 + 1);
                self.truncated = true;
            }
        }
    }

    pub fn push_chunk_lossy(&mut self, chunk: &[u8]) {
        let text = String::from_utf8_lossy(chunk);
        for line in text.lines() {
            self.push_line(line);
        }
    }

    pub fn clear(&mut self) {
        self.lines.clear();
        self.byte_len = 0;
        self.total_bytes = 0;
        self.dropped_bytes = 0;
        self.truncated = false;
    }

    pub fn snapshot(&self) -> StderrSnapshot {
        StderrSnapshot {
            text: self.lines.iter().cloned().collect::<Vec<_>>().join("\n"),
            truncated: self.truncated,
            dropped_bytes: self.dropped_bytes,
            total_bytes: self.total_bytes,
        }
    }

    pub fn line_count(&self) -> usize {
        self.lines.len()
    }
}

/// Truncate a log line to `max_chars` characters, preserving char boundaries.
pub fn truncate_stderr_line(input: &str, max_chars: usize) -> (String, bool) {
    let max_chars = max_chars.max(1);
    if input.chars().count() <= max_chars {
        return (input.to_string(), false);
    }
    let mut output: String = input.chars().take(max_chars).collect();
    output.push('…');
    (output, true)
}

/// Shared handle to a stderr buffer used by spawned processes.
pub type SharedStderrBuffer = Arc<Mutex<StderrBuffer>>;

pub fn shared_stderr_buffer(config: StderrConfig) -> SharedStderrBuffer {
    Arc::new(Mutex::new(StderrBuffer::new(config)))
}

fn lock_buffer(buffer: &SharedStderrBuffer) -> MutexGuard<'_, StderrBuffer> {
    buffer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Spawn a background task draining `reader` into `buffer`.
pub fn spawn_stderr_drain<R>(reader: R, buffer: SharedStderrBuffer) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        drain_stderr(reader, buffer).await;
    })
}

/// Spawn a background task that drains stderr into bounded, redacted warning
/// lines instead of buffering an unbounded line.
pub fn spawn_stderr_log_drain<R>(reader: R, message: &'static str) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        drain_stderr_lines(reader, |line| {
            let safe = redact_for_log(line, 512);
            if !safe.trim().is_empty() {
                tracing::warn!(target: "agent", line = %safe, "{}", message);
            }
        })
        .await;
    })
}

async fn drain_stderr_lines<R, F>(mut reader: R, mut on_line: F)
where
    R: AsyncRead + Unpin,
    F: FnMut(&str),
{
    const CHUNK: usize = 4096;
    // A single line without newline is capped to avoid unbounded memory if a
    // child emits a huge binary blob on stderr.
    const MAX_PENDING_BYTES: usize = 64 * 1024;

    let mut chunk = [0u8; CHUNK];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => {
                if !pending.is_empty() {
                    let line = String::from_utf8_lossy(&pending).into_owned();
                    on_line(&line);
                }
                break;
            }
            Ok(read) => {
                pending.extend_from_slice(&chunk[..read]);
                while let Some(newline) = pending.iter().position(|byte| *byte == b'\n') {
                    let mut line: Vec<u8> = pending.drain(..=newline).collect();
                    if line.last() == Some(&b'\n') {
                        line.pop();
                    }
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    let text = String::from_utf8_lossy(&line).into_owned();
                    on_line(&text);
                }
                if pending.len() > MAX_PENDING_BYTES {
                    let text = String::from_utf8_lossy(&pending).into_owned();
                    on_line(&text);
                    pending.clear();
                }
            }
            Err(error) => {
                on_line(&format!("[stderr read error: {error}]"));
                break;
            }
        }
    }
}

/// Drain `reader` until EOF, splitting lines and pushing them to `buffer`.
///
/// The drain never propagates read errors; it records a sanitized diagnostic
/// line in the buffer and exits so the child can be reaped without panic.
pub async fn drain_stderr<R>(reader: R, buffer: SharedStderrBuffer)
where
    R: AsyncRead + Unpin,
{
    drain_stderr_lines(reader, |line| lock_buffer(&buffer).push_line(line)).await;
}

/// Bounded line reader for a protocol stdout stream.
///
/// `stdout` is strictly isolated from logs: malformed/oversized protocol lines
/// return a typed [`AgentError`] instead of being logged or merged into stderr.
#[derive(Debug)]
pub struct ProtocolLineReader<R> {
    reader: BufReader<R>,
    max_line_bytes: usize,
}

impl<R: AsyncRead + Unpin> ProtocolLineReader<R> {
    pub fn new(reader: R, max_line_bytes: usize) -> Self {
        Self {
            reader: BufReader::new(reader),
            max_line_bytes: max_line_bytes.max(1),
        }
    }

    pub fn max_line_bytes(&self) -> usize {
        self.max_line_bytes
    }

    /// Read the next protocol line (trailing `\r\n` stripped). `Ok(None)` on EOF.
    pub async fn next_line(&mut self) -> Result<Option<String>, AgentError> {
        let mut buffer = Vec::new();
        let read = self
            .reader
            .read_until(b'\n', &mut buffer)
            .await
            .map_err(|error| {
                AgentError::with_kind(
                    AgentErrorKind::Protocol,
                    format!("failed to read agent protocol stdout: {error}"),
                )
            })?;
        if read == 0 {
            return Ok(None);
        }
        if buffer.len() > self.max_line_bytes {
            return Err(AgentError::with_kind(
                AgentErrorKind::Protocol,
                format!(
                    "agent protocol stdout line exceeded {} bytes",
                    self.max_line_bytes
                ),
            ));
        }
        while matches!(buffer.last(), Some(b'\n' | b'\r')) {
            buffer.pop();
        }
        let line = String::from_utf8(buffer).map_err(|_| {
            AgentError::with_kind(
                AgentErrorKind::Protocol,
                "agent protocol stdout line was not valid UTF-8",
            )
        })?;
        Ok(Some(line))
    }

    /// Read the next non-empty JSON frame. Parse errors are reported without
    /// echoing the protocol payload into logs.
    pub async fn next_json(&mut self) -> Result<Option<serde_json::Value>, AgentError> {
        loop {
            let Some(line) = self.next_line().await? else {
                return Ok(None);
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let value = serde_json::from_str(trimmed).map_err(|error| {
                AgentError::with_kind(
                    AgentErrorKind::ProtocolParse,
                    format!("invalid JSON frame on agent protocol stdout: {error}"),
                )
            })?;
            return Ok(Some(value));
        }
    }

    pub fn into_inner(self) -> BufReader<R> {
        self.reader
    }
}

/// Protocol line reader bound to a child process stdout pipe.
pub type ProtocolStdout = ProtocolLineReader<ChildStdout>;

fn redact_bearer_tokens(input: &str, placeholder: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut copied = 0usize;
    while cursor < bytes.len() {
        if let Some(relative) = find_ignore_ascii_case(&input[cursor..], "bearer") {
            let start = cursor + relative;
            let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
            let after_word = start + "bearer".len();
            let after_ok = after_word >= bytes.len() || !bytes[after_word].is_ascii_alphanumeric();
            if before_ok && after_ok {
                let mut token_start = after_word;
                while token_start < bytes.len() && bytes[token_start].is_ascii_whitespace() {
                    token_start += 1;
                }
                let mut token_end = token_start;
                while token_end < bytes.len()
                    && !bytes[token_end].is_ascii_whitespace()
                    && !matches!(bytes[token_end], b',' | b';' | b'}' | b']')
                {
                    token_end += 1;
                }
                if token_end > token_start {
                    output.push_str(&input[copied..start]);
                    if &input[token_start..token_end] != placeholder {
                        output.push_str(placeholder);
                    } else {
                        output.push_str(&input[token_start..token_end]);
                    }
                    copied = token_end;
                    cursor = token_end;
                    continue;
                }
            }
            cursor = after_word;
        } else {
            break;
        }
    }
    output.push_str(&input[copied..]);
    output
}

fn find_ignore_ascii_case(haystack: &str, needle: &str) -> Option<usize> {
    let haystack_lower = haystack.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    haystack_lower.find(&needle_lower)
}

fn redact_key_values(input: &str, placeholder: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut output = String::with_capacity(input.len());
    let mut copied = 0usize;
    let mut index = 0usize;

    while index < len {
        if !is_key_byte(bytes[index]) && bytes[index] != b'"' && bytes[index] != b'\'' {
            index += char_len_at(input, index);
            continue;
        }

        let quoted = bytes[index] == b'"' || bytes[index] == b'\'';
        let (key_start, key_end, after_quote) = if quoted {
            let quote = bytes[index];
            let start = index + 1;
            let mut end = start;
            while end < len && bytes[end] != quote {
                end += 1;
            }
            if end >= len {
                index += 1;
                continue;
            }
            (start, end, Some(end + 1))
        } else {
            if index > 0 && is_key_byte(bytes[index - 1]) {
                let mut end = index;
                while end < len && is_key_byte(bytes[end]) {
                    end += 1;
                }
                index = end;
                continue;
            }
            let start = index;
            let mut end = start;
            while end < len && is_key_byte(bytes[end]) {
                end += 1;
            }
            (start, end, None)
        };
        let key = &input[key_start..key_end];
        let sensitive = is_sensitive_key(key);
        let bearer = key.eq_ignore_ascii_case("bearer");
        if !sensitive && !bearer {
            index = after_quote.unwrap_or(key_end).max(index + 1);
            continue;
        }

        let mut cursor = after_quote.unwrap_or(key_end);
        while cursor < len && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        let mut value_span: Option<(usize, usize)> = None;

        if cursor < len && matches!(bytes[cursor], b'=' | b':') {
            let colon_separator = bytes[cursor] == b':';
            let mut value_cursor = cursor + 1;
            while value_cursor < len && bytes[value_cursor].is_ascii_whitespace() {
                value_cursor += 1;
            }
            if value_cursor < len && matches!(bytes[value_cursor], b'"' | b'\'') {
                let quote = bytes[value_cursor];
                let start = value_cursor + 1;
                let mut end = start;
                while end < len && bytes[end] != quote {
                    if bytes[end] == b'\\' && end + 1 < len {
                        end += 2;
                    } else {
                        end += 1;
                    }
                }
                if end < len && end > start {
                    value_span = Some((start, end));
                }
            } else {
                let start = value_cursor;
                let mut end = start;
                while end < len
                    && (colon_separator
                        || (!bytes[end].is_ascii_whitespace()
                            && !matches!(bytes[end], b',' | b';' | b'}' | b']')))
                    && !matches!(bytes[end], b'\r' | b'\n' | b',' | b';' | b'}' | b']')
                {
                    end += 1;
                }
                if end > start {
                    value_span = Some((start, end));
                }
            }
        } else if bearer && cursor < len {
            let start = cursor;
            let mut end = start;
            while end < len
                && !bytes[end].is_ascii_whitespace()
                && !matches!(bytes[end], b',' | b';' | b'}' | b']')
            {
                end += 1;
            }
            if end > start {
                value_span = Some((start, end));
            }
        }

        if let Some((start, end)) = value_span
            && start >= copied
        {
            output.push_str(&input[copied..start]);
            let current = &input[start..end];
            if current == placeholder || current.is_empty() {
                output.push_str(current);
            } else {
                output.push_str(placeholder);
            }
            copied = end;
            index = end.saturating_add(1);
            continue;
        }

        index = after_quote.unwrap_or(key_end).max(index + 1);
    }

    output.push_str(&input[copied..]);
    output
}

fn is_key_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
}

fn char_len_at(input: &str, index: usize) -> usize {
    input[index..]
        .chars()
        .next()
        .map(char::len_utf8)
        .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn redacts_common_sensitive_fields() {
        let cases = [
            ("api_key=sk-123 secret", "api_key=*** secret"),
            ("OPENAI_API_KEY=sk-live-999", "OPENAI_API_KEY=***"),
            (
                "{\"access_token\":\"tok_abc\",\"ok\":true}",
                "{\"access_token\":\"***\",\"ok\":true}",
            ),
            ("Authorization: Bearer abc.def.ghi", "Authorization: ***"),
            ("Authorization: Basic dXNlcjpwYXNz", "Authorization: ***"),
            ("password: hunter2", "password: ***"),
            ("client_secret='shh'", "client_secret='***'"),
            (
                "input_tokens=42 output_tokens=7",
                "input_tokens=42 output_tokens=7",
            ),
            ("tool call read_file ok", "tool call read_file ok"),
        ];
        for (input, expected) in cases {
            assert_eq!(redact_sensitive(input), expected, "input={input}");
        }
    }

    #[test]
    fn redacts_extra_literal_secrets_and_custom_placeholder() {
        let redactor = Redactor::new(["super-secret-value"]).with_placeholder("[redacted]");
        assert_eq!(
            redactor.redact("token leaked super-secret-value twice super-secret-value"),
            "token leaked [redacted] twice [redacted]"
        );
    }

    #[test]
    fn stderr_buffer_truncates_and_keeps_ring_tail() {
        let mut buffer = StderrBuffer::new(
            StderrConfig::default()
                .with_max_bytes(40)
                .with_max_line_chars(20),
        );
        for line in ["first line", "second line", "third line", "fourth line"] {
            buffer.push_line(line);
        }
        let snapshot = buffer.snapshot();
        assert!(snapshot.truncated);
        assert!(snapshot.dropped_bytes > 0);
        assert!(snapshot.total_bytes > 40);
        assert!(snapshot.text.ends_with("fourth line"));
        assert!(!snapshot.text.contains("first line"));
        assert!(snapshot.text.len() <= 40);

        let mut long = StderrBuffer::new(StderrConfig::default().with_max_line_chars(5));
        long.push_line("abcdefghij");
        let snapshot = long.snapshot();
        assert_eq!(snapshot.text, "abcde…");
        assert!(snapshot.truncated);
    }

    #[test]
    fn redact_for_log_caps_and_removes_secrets() {
        let line = format!(
            "Authorization: Bearer abc.def api_key=sk-live-123 {}",
            "x".repeat(200)
        );
        let redacted = redact_for_log(&line, 64);
        assert!(!redacted.contains("abc.def"));
        assert!(!redacted.contains("sk-live-123"));
        assert!(redacted.chars().count() <= 65);
    }

    #[test]
    fn redact_json_recursively_hides_sensitive_fields() {
        let value = serde_json::json!({
            "token": "tok-secret",
            "nested": { "api_key": "sk-secret", "ok": "Bearer xyz" },
            "list": ["password=hunter2", "safe"]
        });
        let redacted = redact_json_value(&value);
        assert_eq!(redacted["token"], "***");
        assert_eq!(redacted["nested"]["api_key"], "***");
        assert_eq!(redacted["nested"]["ok"], "***");
        assert_eq!(redacted["list"][0], "password=***");
        assert_eq!(redacted["list"][1], "safe");
        let snippet = redact_json_for_log(&value, 32);
        assert!(!snippet.contains("tok-secret"));
        assert!(!snippet.contains("hunter2"));
        assert!(snippet.chars().count() <= 33);
    }

    #[test]
    fn stderr_buffer_redacts_before_storing() {
        let mut buffer = StderrBuffer::new(StderrConfig::default());
        buffer.push_line("API_KEY=supersecret other=value");
        let snapshot = buffer.snapshot();
        assert_eq!(snapshot.text, "API_KEY=*** other=value");
        assert!(!snapshot.text.contains("supersecret"));
    }

    #[test]
    fn truncation_respects_char_boundaries() {
        let (line, truncated) = truncate_stderr_line("你好世界", 2);
        assert!(truncated);
        assert_eq!(line, "你好…");
        let (line, truncated) = truncate_stderr_line("ok", 5);
        assert!(!truncated);
        assert_eq!(line, "ok");
    }

    #[tokio::test]
    async fn protocol_reader_separates_lines_and_rejects_bad_frames() {
        let mut reader =
            ProtocolLineReader::new(&b"{\"jsonrpc\":\"2.0\"}\r\n\nnot-json\n"[..], 1024);
        let frame = reader.next_json().await.unwrap().unwrap();
        assert_eq!(frame["jsonrpc"], "2.0");
        let error = reader.next_json().await.unwrap_err();
        assert_eq!(error.kind, Some(AgentErrorKind::ProtocolParse));
    }

    #[tokio::test]
    async fn protocol_reader_enforces_max_line_size_without_logging_payload() {
        let payload = format!("{}\n", "x".repeat(64));
        let mut reader = ProtocolLineReader::new(payload.as_bytes(), 16);
        let error = reader.next_line().await.unwrap_err();
        assert_eq!(error.kind, Some(AgentErrorKind::Protocol));
        assert!(!error.message.contains("xxxx"));
    }

    #[tokio::test]
    async fn stderr_log_drain_caps_huge_lines() {
        let (mut writer, reader) = tokio::io::duplex(64);
        let huge = format!("api_key=sk-secret {}\n", "x".repeat(100_000));
        let task = spawn_stderr_log_drain(reader, "agent stderr");
        writer.write_all(huge.as_bytes()).await.unwrap();
        drop(writer);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn stderr_drain_handles_partial_lines_and_concurrent_stdout() {
        let (mut writer, reader) = tokio::io::duplex(64);
        let buffer = shared_stderr_buffer(StderrConfig::default());
        let drain = spawn_stderr_drain(reader, buffer.clone());
        writer.write_all(b"API_KEY=abc").await.unwrap();
        writer.write_all(b"_123\nsecond ").await.unwrap();
        writer.write_all(b"line").await.unwrap();
        drop(writer);
        drain.await.unwrap();
        let snapshot = buffer.lock().unwrap().snapshot();
        assert_eq!(snapshot.text, "API_KEY=***\nsecond line");
    }
}
