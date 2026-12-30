//! Split an oversized CardKit payload into adjacent continuation cards.
//!
//! The packer keeps the original element order. Markdown elements are split
//! at newline boundaries when possible so a long answer or command output
//! flows across consecutive cards without losing content. Non-markdown
//! elements are moved to the next card as a unit; if one cannot fit at all the
//! caller can fall back to its normal size-degradation policy.

use serde_json::Value;

/// Return one or more cards that each fit within `cap` serialized bytes.
///
/// `None` means a non-splittable element does not fit on an otherwise empty
/// card, so the caller should degrade the card before splitting.
pub(crate) fn split_card_value(card: Value, cap: usize) -> Option<Vec<Value>> {
    if json_len(&card) <= cap {
        return Some(vec![card]);
    }
    let elements = card
        .get("body")
        .and_then(|body| body.get("elements"))
        .and_then(Value::as_array)?
        .clone();
    if elements.is_empty() {
        return None;
    }
    let mut template = card.clone();
    if let Some(body) = template.get_mut("body").and_then(Value::as_object_mut) {
        body.insert("elements".to_string(), Value::Array(Vec::new()));
    }
    if json_len(&template) > cap {
        return None;
    }

    let mut cards = Vec::new();
    let mut current: Vec<Value> = Vec::new();
    for element in elements {
        if fits(&template, &current, &element, cap) {
            current.push(element);
            continue;
        }
        if !current.is_empty() {
            cards.push(card_with_elements(&template, std::mem::take(&mut current)));
        }
        if fits(&template, &current, &element, cap) {
            current.push(element);
            continue;
        }
        if is_markdown(&element) {
            let pieces = split_markdown_element(&template, &element, cap)?;
            for piece in pieces {
                if fits(&template, &current, &piece, cap) {
                    current.push(piece);
                } else {
                    if !current.is_empty() {
                        cards.push(card_with_elements(&template, std::mem::take(&mut current)));
                    }
                    if !fits(&template, &current, &piece, cap) {
                        return None;
                    }
                    current.push(piece);
                }
            }
        } else {
            return None;
        }
    }
    if !current.is_empty() || cards.is_empty() {
        cards.push(card_with_elements(&template, current));
    }
    Some(cards)
}

fn is_markdown(element: &Value) -> bool {
    element.get("tag").and_then(Value::as_str) == Some("markdown")
        && element.get("content").and_then(Value::as_str).is_some()
}

fn json_len(value: &Value) -> usize {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

fn card_with_elements(template: &Value, elements: Vec<Value>) -> Value {
    let mut card = template.clone();
    card["body"]["elements"] = Value::Array(elements);
    card
}

fn fits(template: &Value, current: &[Value], next: &Value, cap: usize) -> bool {
    let mut elements = Vec::with_capacity(current.len() + 1);
    elements.extend_from_slice(current);
    elements.push(next.clone());
    json_len(&card_with_elements(template, elements)) <= cap
}

fn fits_alone(template: &Value, element: &Value, cap: usize) -> bool {
    fits(template, &[], element, cap)
}

fn split_markdown_element(template: &Value, element: &Value, cap: usize) -> Option<Vec<Value>> {
    let content = element.get("content").and_then(Value::as_str)?.to_string();
    if content.is_empty() {
        return None;
    }
    let mut pieces = Vec::new();
    let mut rest = content.as_str();
    while !rest.is_empty() {
        let max_chars = max_prefix_chars(template, element, rest, cap)?;
        if max_chars == 0 {
            return None;
        }
        let chars: Vec<char> = rest.chars().collect();
        let limit = max_chars.min(chars.len());
        let mut cut = limit;
        if limit < chars.len()
            && let Some(index) = chars[..limit].iter().rposition(|&ch| ch == '\n')
        {
            let candidate = index + 1;
            if candidate >= (limit / 2).max(1) {
                cut = candidate;
            }
        }
        let piece: String = chars[..cut].iter().collect();
        let consumed = piece.len();
        let mut piece_element = element.clone();
        piece_element["content"] = Value::String(piece);
        if !pieces.is_empty()
            && let Some(object) = piece_element.as_object_mut()
        {
            object.remove("element_id");
        }
        pieces.push(piece_element);
        rest = &rest[consumed..];
    }
    Some(pieces)
}

fn max_prefix_chars(template: &Value, element: &Value, rest: &str, cap: usize) -> Option<usize> {
    let chars: Vec<char> = rest.chars().collect();
    let mut element = element.clone();
    element["content"] = Value::String(rest.to_string());
    if fits_alone(template, &element, cap) {
        return Some(chars.len());
    }
    let mut low = 0usize;
    let mut high = chars.len();
    while low < high {
        let mid = (low + high).div_ceil(2);
        let prefix: String = chars[..mid].iter().collect();
        element["content"] = Value::String(prefix);
        if fits_alone(template, &element, cap) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    (low > 0).then_some(low)
}

/// Used by card renderers that expose an explicit multi-card API.
pub(crate) fn split_or_keep(card: Value, cap: usize) -> Vec<Value> {
    match split_card_value(card.clone(), cap) {
        Some(cards) => cards,
        None => vec![card],
    }
}
