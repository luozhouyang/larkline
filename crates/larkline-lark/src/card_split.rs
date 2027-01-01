//! Split an oversized CardKit payload into adjacent continuation cards.
//!
//! The packer keeps the original element order. Markdown elements are split
//! at newline boundaries when possible so a long answer or a long
//! collapsible-panel body flows across consecutive cards without losing
//! content, while balancing open Markdown fenced code blocks across card
//! boundaries. Collapsible panels (including nested tool panels inside the
//! shared tool-calls panel) are split recursively using a stripped panel
//! template so continuation cards repeat the header without repeatedly cloning
//! the full children array. Only content-less structural elements that cannot
//! be split at all make the caller fall back.

use serde_json::Value;

/// Return one or more cards that each fit within `cap` serialized bytes.
///
/// `None` means an element cannot be split or placed even on an otherwise empty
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

    let fit_alone = |element: &Value| fits_alone(&template, element, cap);
    let mut cards = Vec::new();
    let mut current: Vec<Value> = Vec::new();
    for element in elements {
        let pieces = if fit_alone(&element) {
            vec![element]
        } else {
            split_element(&element, cap, &fit_alone)?
        };
        for piece in pieces {
            if fits(&template, &current, &piece, cap) {
                current.push(piece);
                continue;
            }
            if !current.is_empty() {
                cards.push(card_with_elements(&template, std::mem::take(&mut current)));
            }
            if !fits(&template, &current, &piece, cap) {
                return None;
            }
            current.push(piece);
        }
    }
    if !current.is_empty() || cards.is_empty() {
        cards.push(card_with_elements(&template, current));
    }
    Some(cards)
}

/// Split one element into ordered pieces that each satisfy `fit` on their own.
fn split_element(element: &Value, cap: usize, fit: &dyn Fn(&Value) -> bool) -> Option<Vec<Value>> {
    if fit(element) {
        return Some(vec![element.clone()]);
    }
    match element.get("tag").and_then(Value::as_str) {
        Some("markdown") => split_markdown_with(element, cap, fit),
        Some("collapsible_panel") => split_panel(element, cap, fit),
        _ => None,
    }
}

/// Split a collapsible panel by distributing its children across continuation
/// panels with the same header/icon/expanded state.
///
/// A stripped `panel_template` (with `"elements": []`) is allocated once so
/// child/packing checks never clone the entire original children array.
fn split_panel(panel: &Value, cap: usize, fit: &dyn Fn(&Value) -> bool) -> Option<Vec<Value>> {
    let children = panel.get("elements").and_then(Value::as_array)?;
    let panel_template = panel_with_children(panel, &[]);
    if !fit(&panel_template) {
        return None;
    }

    let mut child_pieces: Vec<Value> = Vec::new();
    for child in children {
        let child_fit = |candidate: &Value| {
            let wrapped = panel_with_children(&panel_template, std::slice::from_ref(candidate));
            fit(&wrapped)
        };
        child_pieces.extend(split_element(child, cap, &child_fit)?);
    }

    let mut panel_pieces = Vec::new();
    let mut current: Vec<Value> = Vec::new();
    for piece in child_pieces {
        current.push(piece);
        if fit(&panel_with_children(&panel_template, &current)) {
            continue;
        }
        let overflow = current.pop().expect("just pushed");
        if !current.is_empty() {
            let finished = panel_with_children(&panel_template, &current);
            if !fit(&finished) {
                return None;
            }
            panel_pieces.push(finished);
            current.clear();
        }
        current.push(overflow);
        if !fit(&panel_with_children(&panel_template, &current)) {
            return None;
        }
    }
    if !current.is_empty() {
        let finished = panel_with_children(&panel_template, &current);
        if !fit(&finished) {
            return None;
        }
        panel_pieces.push(finished);
    }
    if panel_pieces.is_empty() {
        Some(vec![panel_template])
    } else {
        Some(panel_pieces)
    }
}

fn panel_with_children(panel_template: &Value, children: &[Value]) -> Value {
    let mut next = panel_template.clone();
    if let Some(object) = next.as_object_mut() {
        object.insert("elements".to_string(), Value::Array(children.to_vec()));
    }
    next
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OpenFence {
    marker: char,
    len: usize,
    opener_line: String,
}

impl OpenFence {
    fn closing_line(&self) -> String {
        std::iter::repeat_n(self.marker, self.len).collect()
    }
}

fn fence_after(initial: Option<&OpenFence>, text: &str) -> Option<OpenFence> {
    let mut state = initial.cloned();
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
        if leading_spaces > 3 {
            continue;
        }
        let trimmed = &line[leading_spaces..];
        let mut chars = trimmed.chars();
        let Some(first) = chars.next() else {
            continue;
        };
        if first != '`' && first != '~' {
            continue;
        }
        let run_len = 1 + chars.take_while(|&ch| ch == first).count();
        if run_len < 3 {
            continue;
        }
        let rest = &trimmed[run_len..];
        match &state {
            None => {
                // CommonMark: backtick info strings cannot contain backticks.
                if first == '`' && rest.contains('`') {
                    continue;
                }
                state = Some(OpenFence {
                    marker: first,
                    len: run_len,
                    opener_line: trimmed.to_string(),
                });
            }
            Some(open) => {
                if open.marker == first && run_len >= open.len && rest.trim().is_empty() {
                    state = None;
                }
            }
        }
    }
    state
}

fn format_balanced_piece(prefix: &str, slice: &str, closing: Option<&str>) -> String {
    let mut out =
        String::with_capacity(prefix.len() + slice.len() + closing.map_or(0, |c| c.len() + 1));
    out.push_str(prefix);
    out.push_str(slice);
    if let Some(close) = closing {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(close);
    }
    out
}

fn split_markdown_with(
    element: &Value,
    cap: usize,
    fit: &dyn Fn(&Value) -> bool,
) -> Option<Vec<Value>> {
    let content = element.get("content").and_then(Value::as_str)?;
    if content.is_empty() {
        return None;
    }

    let mut pieces = Vec::new();
    let mut offset = 0usize;
    let mut active_fence: Option<OpenFence> = None;
    let mut base_element = element.clone();

    while offset < content.len() {
        if !pieces.is_empty()
            && let Some(object) = base_element.as_object_mut()
        {
            object.remove("element_id");
        }

        let rest = &content[offset..];
        let reopen_prefix = active_fence
            .as_ref()
            .map(|fence| format!("{}\n", fence.opener_line))
            .unwrap_or_default();

        // Since each UTF-8 char is at least 1 byte in JSON, inspecting at most
        // `cap + 1` characters is sufficient to bound the binary search in
        // O(cap) instead of O(remaining_len).
        let mut char_ends: Vec<usize> = rest
            .char_indices()
            .take(cap.saturating_add(1))
            .map(|(idx, ch)| idx + ch.len_utf8())
            .collect();
        if char_ends.is_empty() {
            break;
        }
        let covers_all_rest = *char_ends.last().unwrap() == rest.len();

        // Try with the reopened fence prefix first; if the cap is too small to
        // even accommodate the prefix + 1 char, gracefully disable fence
        // reopening for this piece so splitting still succeeds.
        let (effective_prefix, max_chars) = if let Some(max) =
            max_prefix_chars_with(&base_element, &reopen_prefix, rest, &char_ends, fit)
        {
            (reopen_prefix, max)
        } else if !reopen_prefix.is_empty() {
            let max = max_prefix_chars_with(&base_element, "", rest, &char_ends, fit)?;
            (String::new(), max)
        } else {
            return None;
        };

        if max_chars == 0 {
            return None;
        }

        let limit = max_chars.min(char_ends.len());
        let is_complete_tail = covers_all_rest && limit == char_ends.len();
        let mut cut = limit;
        if !is_complete_tail {
            let limit_bytes = char_ends[limit - 1];
            if let Some(newline_byte) = rest[..limit_bytes].rfind('\n') {
                let target_end = newline_byte + 1;
                if let Ok(idx) = char_ends[..limit].binary_search(&target_end) {
                    let candidate = idx + 1;
                    if candidate >= (limit / 2).max(1) {
                        cut = candidate;
                    }
                }
            }
        }

        // Balance open fenced code blocks when splitting mid-block.
        let mut cut_bytes = char_ends[cut - 1];
        let mut next_fence = fence_after(active_fence.as_ref(), &rest[..cut_bytes]);
        let mut final_text = if cut_bytes < rest.len()
            && let Some(ref open) = next_fence
        {
            let closing = open.closing_line();
            let mut candidate_el = base_element.clone();
            let mut chosen_cut = cut;
            let mut chosen_text: Option<String> = None;
            // Shrink cut if appending the closing fence pushes the piece past `fit`.
            while chosen_cut > 0 {
                let bytes = char_ends[chosen_cut - 1];
                let slice = &rest[..bytes];
                let fence_here = fence_after(active_fence.as_ref(), slice);
                let text = match fence_here.as_ref() {
                    Some(f) if bytes < rest.len() => {
                        format_balanced_piece(&effective_prefix, slice, Some(&f.closing_line()))
                    }
                    _ => format_balanced_piece(&effective_prefix, slice, None),
                };
                candidate_el["content"] = Value::String(text.clone());
                if fit(&candidate_el) {
                    cut_bytes = bytes;
                    next_fence = fence_here;
                    chosen_text = Some(text);
                    break;
                }
                // Step back to an earlier newline if possible, else step back by closing length.
                let step = closing.len() + 1;
                let next_cut = chosen_cut.saturating_sub(step);
                if next_cut == 0 {
                    chosen_cut = chosen_cut.saturating_sub(1);
                } else if let Some(nl) = rest[..char_ends[next_cut - 1]].rfind('\n')
                    && let Ok(idx) = char_ends[..next_cut].binary_search(&(nl + 1))
                    && idx + 1 >= (limit / 2).max(1)
                {
                    chosen_cut = idx + 1;
                } else {
                    chosen_cut = next_cut;
                }
            }
            chosen_text.unwrap_or_else(|| {
                // Degenerate tiny cap: fall back to raw slice without closing fence.
                next_fence = None;
                format_balanced_piece(&effective_prefix, &rest[..cut_bytes], None)
            })
        } else {
            format_balanced_piece(&effective_prefix, &rest[..cut_bytes], None)
        };

        // Ensure the final candidate always passes `fit`.
        let mut piece_element = base_element.clone();
        piece_element["content"] = Value::String(std::mem::take(&mut final_text));
        if !fit(&piece_element) {
            return None;
        }
        pieces.push(piece_element);
        offset += cut_bytes;
        active_fence = if offset < content.len() {
            next_fence
        } else {
            None
        };
        char_ends.clear();
    }
    Some(pieces)
}

fn max_prefix_chars_with(
    element: &Value,
    prefix: &str,
    rest: &str,
    char_ends: &[usize],
    fit: &dyn Fn(&Value) -> bool,
) -> Option<usize> {
    if char_ends.is_empty() {
        return None;
    }
    let mut candidate = element.clone();
    let full_end = *char_ends.last().unwrap();
    candidate["content"] = Value::String(format_balanced_piece(prefix, &rest[..full_end], None));
    if fit(&candidate) {
        return Some(char_ends.len());
    }
    let mut low = 0usize;
    let mut high = char_ends.len().saturating_sub(1);
    while low < high {
        let mid = (low + high).div_ceil(2);
        let bytes = char_ends[mid - 1];
        candidate["content"] = Value::String(format_balanced_piece(prefix, &rest[..bytes], None));
        if fit(&candidate) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    (low > 0).then_some(low)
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

/// Used by card renderers that expose an explicit multi-card API.
pub(crate) fn split_or_keep(card: Value, cap: usize) -> Vec<Value> {
    match split_card_value(card.clone(), cap) {
        Some(cards) => cards,
        None => vec![card],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn card_with(elements: Vec<Value>) -> Value {
        json!({
            "schema": "2.0",
            "body": { "elements": elements }
        })
    }

    #[test]
    fn splits_oversized_collapsible_panel_into_continuation_panels() {
        let panel = json!({
            "tag": "collapsible_panel",
            "expanded": true,
            "header": {
                "title": { "tag": "plain_text", "content": "Thinking" }
            },
            "elements": [{ "tag": "markdown", "content": "row\n".repeat(400) }]
        });
        let cap = 2_000;
        let cards = split_card_value(card_with(vec![panel]), cap).expect("splittable");
        assert!(cards.len() > 1);
        let mut reconstructed = String::new();
        for card in &cards {
            let serialized = serde_json::to_string(card).unwrap();
            assert!(serialized.len() <= cap, "{} bytes", serialized.len());
            let elements = card["body"]["elements"].as_array().unwrap();
            for element in elements {
                assert_eq!(element["tag"], "collapsible_panel");
                assert_eq!(
                    element["header"]["title"]["content"],
                    Value::String("Thinking".into())
                );
                reconstructed.push_str(
                    element["elements"][0]["content"]
                        .as_str()
                        .unwrap_or_default(),
                );
            }
        }
        assert_eq!(reconstructed, "row\n".repeat(400));
    }

    #[test]
    fn splits_tool_children_across_repeated_outer_panels() {
        let tools: Vec<Value> = (0..60)
            .map(|index| {
                json!({
                    "tag": "collapsible_panel",
                    "header": {
                        "title": {
                            "tag": "plain_text",
                            "content": format!("bash-{index} · done")
                        }
                    },
                    "elements": [{ "tag": "markdown", "content": "x".repeat(120) }]
                })
            })
            .collect();
        let outer = json!({
            "tag": "collapsible_panel",
            "header": {
                "title": { "tag": "plain_text", "content": "Tool calls (60)" }
            },
            "elements": tools
        });
        let cap = 2_000;
        let cards = split_card_value(card_with(vec![outer]), cap).expect("splittable");
        assert!(cards.len() > 1);
        let mut titles = Vec::new();
        for card in &cards {
            let serialized = serde_json::to_string(card).unwrap();
            assert!(serialized.len() <= cap, "{} bytes", serialized.len());
            let panels = card["body"]["elements"].as_array().unwrap();
            for panel in panels {
                assert_eq!(panel["tag"], "collapsible_panel");
                for child in panel["elements"].as_array().unwrap() {
                    titles.push(
                        child["header"]["title"]["content"]
                            .as_str()
                            .unwrap()
                            .to_string(),
                    );
                }
            }
        }
        assert_eq!(titles.len(), 60);
        assert_eq!(titles.first().unwrap(), "bash-0 · done");
        assert_eq!(titles.last().unwrap(), "bash-59 · done");
    }

    #[test]
    fn balances_fenced_code_blocks_across_card_splits() {
        let mut body = String::from("Intro paragraph.\n\n```rust\n");
        for i in 0..80 {
            body.push_str(&format!("let line_{i} = \"payload_{i:04}\";\n"));
        }
        body.push_str("```\n\nOutro paragraph.");
        let cap = 1_000;
        let cards = split_card_value(
            card_with(vec![json!({ "tag": "markdown", "content": body })]),
            cap,
        )
        .expect("fenced code should split cleanly");
        assert!(cards.len() >= 3, "expected multiple cards: {}", cards.len());
        for (idx, card) in cards.iter().enumerate() {
            let serialized = serde_json::to_string(card).unwrap();
            assert!(
                serialized.len() <= cap,
                "card {idx} exceeded cap: {} > {cap}",
                serialized.len()
            );
            let content = card["body"]["elements"][0]["content"]
                .as_str()
                .expect("markdown content");
            assert!(
                fence_after(None, content).is_none(),
                "card {idx} left an unclosed code fence:\n{content}"
            );
        }
        let middle = cards[1]["body"]["elements"][0]["content"].as_str().unwrap();
        assert!(
            middle.starts_with("```rust\n"),
            "continuation card must reopen the same code fence language: {middle}"
        );
        let last = cards.last().unwrap()["body"]["elements"][0]["content"]
            .as_str()
            .unwrap();
        assert!(last.contains("Outro paragraph."), "{last}");
    }
}
