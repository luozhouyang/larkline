//! Secret redaction shared by cards, logs and previews.

pub fn is_sensitive_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|c| !matches!(c, '_' | '-' | ' ' | '\t'))
        .flat_map(char::to_lowercase)
        .collect();
    if normalized.is_empty() {
        return false;
    }
    matches!(
        normalized.as_str(),
        "authorization"
            | "proxyauthorization"
            | "cookie"
            | "setcookie"
            | "token"
            | "bearertoken"
            | "accesstoken"
            | "refreshtoken"
            | "idtoken"
            | "apikey"
            | "xapikey"
            | "secret"
            | "secrets"
            | "clientsecret"
            | "appsecret"
            | "password"
            | "passwd"
            | "pwd"
            | "credential"
            | "credentials"
            | "privatekey"
            | "secretkey"
            | "sessiontoken"
            | "sessionkey"
            | "auth"
            | "authtoken"
            | "authorizationtoken"
    ) || normalized.ends_with("secret")
        || normalized.ends_with("password")
        || normalized.ends_with("passwd")
        || normalized.ends_with("token")
        || normalized.ends_with("apikey")
        || normalized.ends_with("privatekey")
        || normalized.ends_with("cookie")
        || normalized.ends_with("credential")
        || normalized.ends_with("credentials")
}

/// Conservative free-text redaction for commands, previews, descriptions and
/// log-like payload strings.
///
/// Redacts `Bearer <token>` values, sensitive `key=value` / `key: value`
/// pairs (including quoted JSON keys) and common token prefixes while leaving
/// unrelated text and identifiers intact.
pub fn redact_sensitive_text(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        let boundary_before = i == 0 || !is_ascii_key_char(bytes[i - 1]);

        if boundary_before {
            // Standalone bearer credentials ("Bearer abc.def").
            if starts_with_ascii_case(&bytes[i..], "Bearer") {
                let after = i + "Bearer".len();
                if after < bytes.len() && bytes[after].is_ascii_whitespace() {
                    let mut j = after;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    let start = j;
                    while j < bytes.len() && !is_value_delimiter(bytes[j]) {
                        j += 1;
                    }
                    if j > start {
                        out.push_str(&input[i..start]);
                        out.push_str("[REDACTED]");
                        i = j;
                        continue;
                    }
                }
            }

            // Sensitive key/value pairs, optionally with a quoted key.
            let (key_start, quote) = if b == b'"' || b == b'\'' || b == b'`' {
                (i + 1, Some(b))
            } else {
                (i, None)
            };
            let mut key_end = key_start;
            while key_end < bytes.len() && is_ascii_key_char(bytes[key_end]) {
                key_end += 1;
            }
            if key_end > key_start {
                let key = &input[key_start..key_end];
                let after_key = if let Some(q) = quote {
                    if key_end < bytes.len() && bytes[key_end] == q {
                        key_end + 1
                    } else {
                        key_end
                    }
                } else {
                    key_end
                };
                if is_sensitive_key(key) {
                    let mut sep = after_key;
                    while sep < bytes.len() && bytes[sep].is_ascii_whitespace() {
                        sep += 1;
                    }
                    if sep < bytes.len() && (bytes[sep] == b':' || bytes[sep] == b'=') {
                        let mut value_start = sep + 1;
                        while value_start < bytes.len() && bytes[value_start].is_ascii_whitespace()
                        {
                            value_start += 1;
                        }
                        if value_start < bytes.len() {
                            let value_quote = if matches!(bytes[value_start], b'"' | b'\'' | b'`') {
                                Some(bytes[value_start])
                            } else {
                                None
                            };
                            let content_start =
                                value_quote.map_or(value_start, |_| value_start + 1);
                            let mut content_end = content_start;
                            if let Some(q) = value_quote {
                                while content_end < bytes.len() && bytes[content_end] != q {
                                    content_end += 1;
                                }
                            } else if let Some(scheme_len) =
                                ["Bearer", "Basic"].iter().find_map(|scheme| {
                                    starts_with_ascii_case(&bytes[content_start..], scheme)
                                        .then_some(scheme.len())
                                })
                            {
                                let after_scheme = content_start + scheme_len;
                                if after_scheme < bytes.len()
                                    && bytes[after_scheme].is_ascii_whitespace()
                                {
                                    let mut token_end = after_scheme;
                                    while token_end < bytes.len()
                                        && bytes[token_end].is_ascii_whitespace()
                                    {
                                        token_end += 1;
                                    }
                                    while token_end < bytes.len()
                                        && !bytes[token_end].is_ascii_whitespace()
                                        && !is_value_delimiter(bytes[token_end])
                                    {
                                        token_end += 1;
                                    }
                                    content_end = token_end;
                                }
                            }
                            if content_end == content_start && value_quote.is_none() {
                                while content_end < bytes.len()
                                    && !is_value_delimiter(bytes[content_end])
                                    && !bytes[content_end].is_ascii_whitespace()
                                {
                                    content_end += 1;
                                }
                            }
                            if content_end > content_start || value_quote.is_some() {
                                out.push_str(&input[i..content_start]);
                                out.push_str("[REDACTED]");
                                if let Some(q) = value_quote {
                                    if content_end < bytes.len() && bytes[content_end] == q {
                                        out.push(q as char);
                                        i = content_end + 1;
                                    } else {
                                        i = content_end;
                                    }
                                } else {
                                    i = content_end;
                                }
                                continue;
                            }
                        }
                    }
                }
            }

            // Common opaque credential prefixes even without a key label.
            let mut redacted_prefix = false;
            for prefix in [
                "sk-",
                "ghp_",
                "gho_",
                "ghu_",
                "ghs_",
                "github_pat_",
                "xoxb-",
                "xoxp-",
                "xoxa-",
                "AKIA",
                "ASIA",
            ] {
                if starts_with_ascii_case(&bytes[i..], prefix) {
                    let mut j = i + prefix.len();
                    while j < bytes.len() && !is_value_delimiter(bytes[j]) {
                        j += 1;
                    }
                    if j > i + prefix.len() {
                        out.push_str("[REDACTED]");
                        i = j;
                        redacted_prefix = true;
                        break;
                    }
                }
            }
            if redacted_prefix {
                continue;
            }
        }

        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn starts_with_ascii_case(haystack: &[u8], needle: &str) -> bool {
    haystack.len() >= needle.len()
        && haystack[..needle.len()].eq_ignore_ascii_case(needle.as_bytes())
}

fn is_ascii_key_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn is_value_delimiter(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(
            byte,
            b',' | b';' | b'&' | b'}' | b']' | b')' | b'<' | b'>' | b'"' | b'\'' | b'`'
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn redacts_tokens_and_sensitive_keys() {
        assert_eq!(
            redact_sensitive_text("Authorization: Bearer abc.def"),
            "Authorization: [REDACTED]"
        );
        assert_eq!(
            redact_sensitive_text("api_key=sk-secret123"),
            "api_key=[REDACTED]"
        );
        assert!(redact_sensitive_text("plain hello").contains("hello"));
    }
}
