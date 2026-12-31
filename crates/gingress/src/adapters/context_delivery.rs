//! In-order context delivery with lossless paging and a continuation breadcrumb.

use std::{borrow::Cow, collections::VecDeque};

use gobby_core::config::context_delivery::{CONTINUATION_PREFIX, label_budget, page_room};
pub use gobby_core::config::context_delivery::{
    MAX_CONTEXT_LABEL_CHARS, minimum_additional_context_limit,
};

use super::degradation::{ContextError, ContextPiece};

pub const ADDITIONAL_CONTEXT_LIMIT: usize = 9_950;
pub const INLINE_CONTEXT_HEADROOM: usize = 450;
const SEPARATORS: &[&str] = &["\n\n", "\n", " "];

impl ContextPiece {
    pub fn label(&self) -> Cow<'_, str> {
        if self.number == 0 {
            Cow::Borrowed(&self.part)
        } else {
            Cow::Owned(format!(
                "{} (page {}/{})",
                self.part, self.number, self.total
            ))
        }
    }

    pub fn text(&self) -> Cow<'_, str> {
        if self.number == 0 {
            Cow::Borrowed(&self.body)
        } else {
            Cow::Owned(format!("[{}]\n{}", self.label(), self.body))
        }
    }

    /// Whether this stored piece can be delivered even with a full continuation breadcrumb.
    pub fn can_page(&self, limit: usize) -> bool {
        self.text().chars().count() <= page_room(limit)
            || page(&self.part, &self.body, limit, self.number.max(1)).is_ok()
    }
}

fn continuation(queue: &VecDeque<ContextPiece>, skip: usize, limit: usize) -> String {
    breadcrumb(
        queue.iter().skip(skip).map(ContextPiece::label),
        queue.len() - skip,
        limit,
    )
}

/// Name whole labels in order within the label budget and count the rest of the
/// `remaining` pieces, which may include pieces that have no label here.
fn breadcrumb<'a>(
    labels: impl Iterator<Item = Cow<'a, str>>,
    remaining: usize,
    limit: usize,
) -> String {
    if remaining == 0 {
        return String::new();
    }
    let mut text = String::from(CONTINUATION_PREFIX);
    let mut named = 0;
    let mut used = 0;
    for label in labels {
        let cost = label.chars().count() + if named > 0 { 2 } else { 0 };
        if used + cost > label_budget(limit) {
            break;
        }
        if named > 0 {
            text.push_str(", ");
        }
        text.push_str(&label);
        named += 1;
        used += cost;
    }
    if named < remaining {
        if named != 0 {
            text.push(' ');
        }
        text.push_str(&format!("(+{} more)", remaining - named));
    }
    text
}

fn remaining_body<'a>(
    queue: &VecDeque<ContextPiece>,
    head: &'a ContextPiece,
) -> (usize, Cow<'a, str>, usize) {
    if head.number == 0 {
        return (1, Cow::Borrowed(&head.body), 1);
    }
    let mut raw = head.body.clone();
    let mut consumed = 1;
    for (number, piece) in (head.number..=head.total).skip(1).zip(queue.iter().skip(1)) {
        if piece.part != head.part || piece.number != number || piece.total != head.total {
            break;
        }
        raw.push_str(&piece.body);
        consumed += 1;
    }
    (consumed, Cow::Owned(raw), head.number)
}

fn split_to_budget<'a>(
    text: &'a str,
    budget: usize,
    separators: &[&str],
) -> Result<Vec<&'a str>, ContextError> {
    let chars = text.chars().count();
    if chars <= budget {
        return Ok(vec![text]);
    }
    let Some((separator, finer)) = separators.split_first() else {
        return Err(ContextError::Unpageable(format!(
            "{chars}-character run has no paragraph, line or word boundary to page within a {budget}-character page budget"
        )));
    };
    let mut pieces = Vec::new();
    let (mut start, mut end, mut current_chars) = (0, 0, 0);
    for unit in text.split_inclusive(*separator) {
        for piece in split_to_budget(unit, budget, finer)? {
            let chars = piece.chars().count();
            if current_chars + chars > budget {
                pieces.push(&text[start..end]);
                start = end;
                current_chars = 0;
            }
            current_chars += chars;
            end += piece.len();
        }
    }
    if start < end {
        pieces.push(&text[start..end]);
    }
    Ok(pieces)
}

fn page(
    part: &str,
    body: &str,
    limit: usize,
    first: usize,
) -> Result<Vec<ContextPiece>, ContextError> {
    let room = page_room(limit);
    let error = || {
        ContextError::InsufficientPageRoom(format!(
            "additionalContext limit {limit} is too small to page {part}"
        ))
    };
    let mut budget = room;
    while budget > 0 {
        let bodies = split_to_budget(body, budget, SEPARATORS)?;
        let last = first
            .checked_add(bodies.len().saturating_sub(1))
            .ok_or_else(error)?;
        let pages: Vec<_> = bodies
            .into_iter()
            .enumerate()
            .map(|(index, body)| ContextPiece {
                part: part.to_owned(),
                body: body.to_owned(),
                number: first + index,
                total: last,
            })
            .collect();
        let excess = pages
            .iter()
            .map(|piece| piece.text().chars().count().saturating_sub(room))
            .max()
            .unwrap_or(0);
        if excess == 0 {
            return Ok(pages);
        }
        budget = budget.saturating_sub(excess);
    }
    Err(error())
}

pub(crate) struct ContextDelivery {
    pub text: String,
    pub shipped: Vec<String>,
    pub waiting: Vec<ContextPiece>,
}

pub(crate) fn deliver_context(
    mut queue: VecDeque<ContextPiece>,
    limit: usize,
) -> Result<ContextDelivery, ContextError> {
    queue.retain(|piece| !piece.body.is_empty());
    let mut text = String::new();
    let mut text_chars = 0;
    let mut shipped = Vec::new();
    while let Some(head) = queue.front() {
        let separator = if text.is_empty() || head.number > 1 {
            ""
        } else {
            "\n\n"
        };
        let piece = head.text();
        let continuation = continuation(&queue, 1, limit);
        let candidate_chars = text_chars + separator.len() + piece.chars().count();
        let breadcrumb_chars = if continuation.is_empty() {
            0
        } else {
            2 + continuation.chars().count()
        };
        if candidate_chars + breadcrumb_chars <= limit {
            text.push_str(separator);
            text.push_str(&piece);
            text_chars = candidate_chars;
            shipped.push(head.label().into_owned());
            queue.pop_front();
        } else if !shipped.is_empty() {
            break;
        } else {
            let (consumed, body, first) = remaining_body(&queue, head);
            let pages = page(&head.part, &body, limit, first)?;
            queue.drain(..consumed);
            for page in pages.into_iter().rev() {
                queue.push_front(page);
            }
        }
    }
    let breadcrumb = continuation(&queue, 0, limit);
    if !breadcrumb.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&breadcrumb);
    }
    Ok(ContextDelivery {
        text,
        shipped,
        waiting: queue.into(),
    })
}
