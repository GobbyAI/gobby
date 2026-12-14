//! Python's page builders (`_paging.py:96-146`, `_batch.py:118-202`): the
//! largest lossless page inside the response budget, cut back to the last
//! paragraph or line boundary unless it finishes the body.

use serde_json::{Value, json};

use super::cursor::{
    BatchCursor, CursorState, Fail, cursor_error, encode_batch_cursor, encode_cursor,
};

/// Python `RESPONSE_BUDGET_BYTES`.
const RESPONSE_BUDGET_BYTES: usize = 15_000;
/// The serialized `{"success":true,"result":` and closing `}` around a result.
const ENVELOPE_BYTES: usize = "{\"success\":true,\"result\":}".len();

/// The size of the whole delivered envelope, which is what the caller receives.
fn fits(result: &Value) -> bool {
    result.to_string().len() + ENVELOPE_BYTES <= RESPONSE_BUDGET_BYTES
}

/// Python `build_content_page`. `respond` receives the chunk, its start and
/// end byte offsets, whether it completes the body, and the next cursor.
pub(super) fn build_content_page(
    content: &str,
    state: &CursorState,
    respond: impl Fn(&str, usize, usize, bool, Option<String>) -> Value,
) -> Result<Value, Fail> {
    let remaining = remaining_after(content, state.offset)?;
    let candidate = |end: usize| -> Value {
        let chunk = remaining.get(..end).unwrap_or_default();
        let stop = state.offset + chunk.len();
        let complete = end == remaining.len();
        let next = (!complete).then(|| {
            encode_cursor(&CursorState {
                offset: stop,
                ..state.clone()
            })
        });
        respond(chunk, state.offset, stop, complete, next)
    };
    let bounds = char_bounds(remaining);
    let largest = largest_fit(&bounds, |end| Ok(fits(&candidate(end))))?;
    if largest == 0 && !remaining.is_empty() {
        return Err(Fail::Internal(
            "Skill response metadata leaves no room for content".to_owned(),
        ));
    }
    let response = candidate(semantic_end(remaining, largest));
    if !fits(&response) {
        return Err(Fail::Internal(
            "Skill response exceeds the internal delivery budget".to_owned(),
        ));
    }
    Ok(response)
}

/// Python `build_batch_page` over `(identity, marked content)` bodies.
pub(super) fn build_batch_page(
    bodies: &[(String, String)],
    state: &BatchCursor,
    unavailable: &[Value],
) -> Result<Value, Fail> {
    let total = bodies.len();
    if state.index > total || (state.index == total && state.offset != 0) {
        return Err(cursor_error("Cursor position exceeds the batch"));
    }
    let mut index = state.index;
    let mut items: Vec<(&str, &str)> = Vec::new();
    if state.offset == 0 {
        while let Some((identity, content)) = bodies.get(index) {
            let mut trial = items.clone();
            trial.push((identity.as_str(), content.as_str()));
            let completed: Vec<&str> = trial.iter().map(|(identity, _)| *identity).collect();
            let next = continue_at(state, total, index + 1, 0)?;
            if !fits(&batch_response(&trial, &completed, next, unavailable)) {
                break;
            }
            items = trial;
            index += 1;
        }
    }
    let response = if !items.is_empty() || index == total {
        let completed: Vec<&str> = items.iter().map(|(identity, _)| *identity).collect();
        let next = continue_at(state, total, index, 0)?;
        batch_response(&items, &completed, next, unavailable)
    } else {
        oversized_body_page(bodies, state, index, unavailable)?
    };
    if !fits(&response) {
        return Err(Fail::Internal(
            "Batch response exceeds the internal delivery budget".to_owned(),
        ));
    }
    Ok(response)
}

/// Python `_oversized_body_page`: one body no page holds whole.
fn oversized_body_page(
    bodies: &[(String, String)],
    state: &BatchCursor,
    index: usize,
    unavailable: &[Value],
) -> Result<Value, Fail> {
    let total = bodies.len();
    let Some((identity, content)) = bodies.get(index) else {
        return Err(cursor_error("Cursor position exceeds the batch"));
    };
    let offset = state.offset;
    let remaining = remaining_after(content, offset)?;
    let candidate = |end: usize| -> Result<Value, Fail> {
        let chunk = remaining.get(..end).unwrap_or_default();
        let complete = end == remaining.len();
        let next = if complete {
            continue_at(state, total, index + 1, 0)?
        } else {
            continue_at(state, total, index, offset + chunk.len())?
        };
        let completed: Vec<&str> = if complete {
            vec![identity.as_str()]
        } else {
            Vec::new()
        };
        Ok(batch_response(
            &[(identity.as_str(), chunk)],
            &completed,
            next,
            unavailable,
        ))
    };
    let bounds = char_bounds(remaining);
    let largest = largest_fit(&bounds, |end| candidate(end).map(|page| fits(&page)))?;
    if largest == 0 {
        return Err(Fail::Internal(
            "Batch response metadata leaves no room for content".to_owned(),
        ));
    }
    candidate(semantic_end(remaining, largest))
}

fn continue_at(
    state: &BatchCursor,
    total: usize,
    index: usize,
    offset: usize,
) -> Result<Option<String>, Fail> {
    if index >= total {
        return Ok(None);
    }
    encode_batch_cursor(&BatchCursor {
        index,
        offset,
        ..state.clone()
    })
    .map(Some)
}

fn batch_response(
    items: &[(&str, &str)],
    completed: &[&str],
    next: Option<String>,
    unavailable: &[Value],
) -> Value {
    let instructions: Vec<Value> = items
        .iter()
        .map(|(identity, content)| json!({"identity": identity, "content": content}))
        .collect();
    let complete = next.is_none();
    let mut page = json!({
        "view": "brief",
        "instructions": instructions,
        "page": {"completed": completed, "complete": complete, "next_cursor": next},
    });
    if !unavailable.is_empty() {
        page["unavailable"] = Value::Array(unavailable.to_vec());
    }
    page
}

/// The body after `offset`, refused as Python refuses it.
fn remaining_after(content: &str, offset: usize) -> Result<&str, Fail> {
    if offset > content.len() {
        return Err(cursor_error("Cursor offset exceeds content length"));
    }
    content
        .get(offset..)
        .ok_or_else(|| cursor_error("Cursor offset is not a UTF-8 boundary"))
}

/// `bounds[k]` is the byte length of the first `k` characters.
fn char_bounds(text: &str) -> Vec<usize> {
    text.char_indices()
        .map(|(start, _)| start)
        .chain(std::iter::once(text.len()))
        .collect()
}

/// Python's binary search over character counts, returned as a byte length.
fn largest_fit(
    bounds: &[usize],
    fits: impl Fn(usize) -> Result<bool, Fail>,
) -> Result<usize, Fail> {
    let mut low = 0;
    let mut high = bounds.len().saturating_sub(1);
    while low < high {
        let middle = (low + high).div_ceil(2);
        if fits(bounds.get(middle).copied().unwrap_or_default())? {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    Ok(bounds.get(low).copied().unwrap_or_default())
}

/// Python `semantic_length`, applied only when the page does not finish the body.
fn semantic_end(remaining: &str, largest: usize) -> usize {
    if largest >= remaining.len() {
        return largest;
    }
    let prefix = remaining.get(..largest).unwrap_or_default();
    if let Some(blank_line) = prefix.rfind("\n\n") {
        return blank_line + 2;
    }
    if let Some(newline) = prefix.rfind('\n') {
        return newline + 1;
    }
    largest
}
