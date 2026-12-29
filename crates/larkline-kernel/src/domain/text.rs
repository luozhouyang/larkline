//! Small pure text helpers shared by adapters and application layers.

/// Truncate by Unicode scalar count, appending an ellipsis when content was cut.
pub fn truncate_chars(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        value.to_string()
    } else {
        let mut out: String = value.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// Mask local parts of email addresses while preserving the domain.
pub fn mask_emails(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    for piece in input.split_inclusive(char::is_whitespace) {
        let content_len = piece.find(char::is_whitespace).unwrap_or(piece.len());
        let token = &piece[..content_len];
        let whitespace = &piece[content_len..];
        let trimmed = token.trim_end_matches(|c: char| ".,;:!)»」".contains(c));
        let suffix = &token[trimmed.len()..];
        if let Some((local, domain)) = trimmed.split_once('@')
            && !local.is_empty()
            && domain.contains('.')
            && !domain.starts_with('.')
        {
            let prefix: String = local.chars().take(1).collect();
            output.push_str(&prefix);
            output.push_str("[at]");
            output.push_str(domain);
            output.push_str(suffix);
        } else {
            output.push_str(token);
        }
        output.push_str(whitespace);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_email_addresses() {
        assert_eq!(mask_emails("mail a@example.org."), "mail a[at]example.org.");
    }

    #[test]
    fn truncates_by_chars() {
        assert_eq!(truncate_chars("你好世界", 2), "你好…");
    }
}
