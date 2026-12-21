//! Strongly typed identifiers used across domain and adapter boundaries.

use std::fmt;
use std::str::FromStr;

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
