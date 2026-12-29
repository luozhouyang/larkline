//! Strongly typed identifiers used across domain and adapter boundaries.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::{LazyLock, RwLock};

macro_rules! string_id {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_string())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = std::convert::Infallible;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Ok(Self(value.to_string()))
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    };
}

string_id!(ChatId);
string_id!(OpenId);
string_id!(MessageId);
string_id!(ScopeKey);

impl ScopeKey {
    pub fn chat(chat_id: impl AsRef<str>, thread_id: Option<&str>) -> Self {
        let chat_id = chat_id.as_ref();
        match thread_id.filter(|value| !value.trim().is_empty()) {
            Some(thread_id) => Self(format!("{chat_id}:{thread_id}")),
            None => Self(chat_id.to_string()),
        }
    }

    pub fn doc(hash: &str) -> Self {
        Self(format!("doc:{hash}"))
    }

    pub fn comment(hash: &str) -> Self {
        Self(format!("comment:{hash}"))
    }

    pub fn meeting(id: &str) -> Self {
        Self(format!("meeting:{id}"))
    }
}

string_id!(ProfileId);
string_id!(RuntimeId);
string_id!(ConversationScopeId);
string_id!(SessionId);
string_id!(AgentSessionRecordId);
string_id!(TurnId);
string_id!(EventId);
string_id!(InteractionId);
string_id!(WorkspaceId);

#[derive(Debug, Default)]
struct ProviderInterner {
    index: HashMap<&'static str, u32>,
    strings: Vec<&'static str>,
}

static PROVIDER_INTERNER: LazyLock<RwLock<ProviderInterner>> =
    LazyLock::new(|| RwLock::new(ProviderInterner::default()));

/// Provider identifier backed by a process-wide string interner.
///
/// Provider ids are stored as a small interned handle so the type stays `Copy`
/// across driver/runtime APIs while preserving arbitrary-length, string-exact
/// JSON encoding (unknown ids in existing config/session files are never
/// truncated or rejected).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProviderId {
    id: u32,
}

impl ProviderId {
    pub fn new(value: impl AsRef<str>) -> Self {
        let value = value.as_ref();
        {
            let interner = PROVIDER_INTERNER
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(id) = interner.index.get(value) {
                return Self { id: *id };
            }
        }
        let mut interner = PROVIDER_INTERNER
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(id) = interner.index.get(value) {
            return Self { id: *id };
        }
        let leaked: &'static str = Box::leak(value.to_string().into_boxed_str());
        let id = u32::try_from(interner.strings.len()).expect("provider id interner overflow");
        interner.strings.push(leaked);
        interner.index.insert(leaked, id);
        Self { id }
    }

    pub fn as_str(&self) -> &str {
        let interner = PROVIDER_INTERNER
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        interner.strings[self.id as usize]
    }

    pub fn into_string(self) -> String {
        self.as_str().to_string()
    }
}

impl PartialOrd for ProviderId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ProviderId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl From<String> for ProviderId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for ProviderId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<&String> for ProviderId {
    fn from(value: &String) -> Self {
        Self::new(value)
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ProviderId").field(&self.as_str()).finish()
    }
}

impl FromStr for ProviderId {
    type Err = std::convert::Infallible;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self::new(value))
    }
}

impl AsRef<str> for ProviderId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl serde::Serialize for ProviderId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for ProviderId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(Self::new(value))
    }
}

impl ProviderId {
    pub const CLAUDE: &'static str = "claude";
    pub const CODEX: &'static str = "codex";
    pub const OPENCODE: &'static str = "opencode";
    pub const PI: &'static str = "pi";
    pub const OMP: &'static str = "omp";
    pub const ANTIGRAVITY: &'static str = "antigravity";
    pub const COPILOT: &'static str = "copilot";
    pub const QWEN: &'static str = "qwen";
    pub const CURSOR: &'static str = "cursor";
    pub const KIMI: &'static str = "kimi";
    pub const KIRO: &'static str = "kiro";
    pub const GOOSE: &'static str = "goose";

    /// Whether `raw` is a valid custom provider id slug.
    pub fn is_valid_slug(raw: &str) -> bool {
        let bytes = raw.as_bytes();
        if bytes.is_empty() || bytes.len() > 64 {
            return false;
        }
        let first = bytes[0] as char;
        if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
            return false;
        }
        bytes[1..]
            .iter()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
    }

    /// Normalize user input (alias resolution + lowercase + slug validation).
    pub fn parse_canonical(raw: &str) -> Option<Self> {
        crate::provider_catalog::canonical_provider_id(raw)
    }

    /// Environment variable used to override this provider's binary:
    /// uppercase id with non-alphanumeric characters replaced by `_`,
    /// suffixed with `_BIN`.
    pub fn env_bin_var(&self) -> String {
        let mut name = String::with_capacity(self.as_str().len() + 4);
        for ch in self.as_str().chars() {
            if ch.is_ascii_alphanumeric() {
                name.push(ch.to_ascii_uppercase());
            } else {
                name.push('_');
            }
        }
        name.push_str("_BIN");
        name
    }

    pub fn provider_id(&self) -> &str {
        self.as_str()
    }

    pub fn from_provider_id(value: &str) -> Option<Self> {
        Self::parse_canonical(value)
    }

    pub fn display_name(&self) -> String {
        crate::provider_catalog::display_name_for(self)
    }

    pub fn binary_name(&self) -> String {
        crate::provider_catalog::binary_name_for(self)
    }

    pub fn default_transport(&self) -> crate::domain::runtime::AgentTransport {
        crate::provider_catalog::default_transport_for(self)
    }
}
