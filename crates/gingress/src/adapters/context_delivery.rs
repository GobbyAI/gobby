//! In-order context delivery with lossless paging and a continuation breadcrumb.

use std::{borrow::Cow, collections::VecDeque, sync::OnceLock};

use super::degradation::{ContextError, ContextPiece};

pub const ADDITIONAL_CONTEXT_LIMIT: usize = 9_950;
pub const INLINE_CONTEXT_HEADROOM: usize = 450;
pub const MAX_CONTEXT_LABEL_CHARS: usize = 200;
const PAGE_NUMBER_DIGITS: usize = 6;
const CONTINUATION_LABEL_BUDGET: usize = 400;
const CONTINUATION_PREFIX: &str = "context continues on the next delivery: ";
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
}

fn label_budget(limit: usize) -> usize {
    (limit / 4).clamp(1, CONTINUATION_LABEL_BUDGET)
}

fn page_room(limit: usize) -> usize {
    let reserve = CONTINUATION_PREFIX.len() + label_budget(limit) + " (+999999 more)".len();
    limit.saturating_sub(reserve + "\n\n".len())
}

pub fn minimum_additional_context_limit() -> usize {
    static MINIMUM: OnceLock<usize> = OnceLock::new();
    *MINIMUM.get_or_init(|| {
        let header = MAX_CONTEXT_LABEL_CHARS + 2 * PAGE_NUMBER_DIGITS + "[ (page /)]\n".len();
        let mut limit = header + 1;
        while page_room(limit) <= header {
            limit += 1;
        }
        limit
    })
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

/// Split one context part into pieces that each fit a delivery: the whole part unpaged
/// (number 0, total 0) when its text fits the page room, otherwise its numbered pages.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the staged context queue is not wired yet")
)]
pub(crate) fn split_context_piece(
    part: &str,
    body: &str,
    limit: usize,
) -> Result<Vec<ContextPiece>, ContextError> {
    if body.chars().count() <= page_room(limit) {
        return Ok(vec![ContextPiece {
            part: part.to_owned(),
            body: body.to_owned(),
            number: 0,
            total: 0,
        }]);
    }
    page(part, body, limit, 1)
}

/// One delivery of staged context: the shipped text with its continuation breadcrumb,
/// and the ids of exactly the pieces it carries.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the staged context queue is not wired yet")
)]
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct StagedContextDelivery {
    pub text: String,
    pub shipped_ids: Vec<String>,
}

/// Render an ordered prefix of staged pieces whole, two newlines apart, ending with a
/// breadcrumb for the deferred pieces plus `queued_after` caller-withheld ones. A piece is
/// never paged again or clipped: the first one that does not fit, with the breadcrumb for
/// everything after it, defers with every later piece. When no piece fits at all, the
/// caller keeps its whole queue.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the staged context queue is not wired yet")
)]
pub(crate) fn render_staged_context(
    pieces: &[(String, ContextPiece)],
    queued_after: usize,
    limit: usize,
) -> Result<StagedContextDelivery, ContextError> {
    let rest = |from: usize| {
        breadcrumb(
            pieces[from..].iter().map(|(_, piece)| piece.label()),
            pieces.len() - from + queued_after,
            limit,
        )
    };
    let mut text = String::new();
    let mut text_chars = 0;
    let mut shipped = 0;
    for (_, piece) in pieces {
        let body = piece.text();
        let separator = if text.is_empty() { "" } else { "\n\n" };
        let candidate_chars = text_chars + separator.len() + body.chars().count();
        let after = rest(shipped + 1);
        let breadcrumb_chars = if after.is_empty() {
            0
        } else {
            2 + after.chars().count()
        };
        if candidate_chars + breadcrumb_chars > limit {
            break;
        }
        text.push_str(separator);
        text.push_str(&body);
        text_chars = candidate_chars;
        shipped += 1;
    }
    if let (0, Some((_, head))) = (shipped, pieces.first()) {
        return Err(ContextError::InsufficientPageRoom(format!(
            "additionalContext limit {limit} is too small to ship {}",
            head.label()
        )));
    }
    let after = rest(shipped);
    if text.is_empty() && after.chars().count() > limit {
        return Err(ContextError::InsufficientPageRoom(format!(
            "additionalContext limit {limit} is too small for the continuation"
        )));
    }
    if !after.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&after);
    }
    Ok(StagedContextDelivery {
        text,
        shipped_ids: pieces[..shipped].iter().map(|(id, _)| id.clone()).collect(),
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn piece(part: &str, body: &str) -> ContextPiece {
        ContextPiece {
            part: part.to_owned(),
            body: body.to_owned(),
            number: 0,
            total: 0,
        }
    }

    fn staged(id: &str, part: &str, body: &str) -> (String, ContextPiece) {
        (id.to_owned(), piece(part, body))
    }

    fn delivery(text: &str, shipped_ids: &[&str]) -> StagedContextDelivery {
        StagedContextDelivery {
            text: text.to_owned(),
            shipped_ids: shipped_ids.iter().map(|id| (*id).to_owned()).collect(),
        }
    }

    /// Unicode paragraphs long enough to need several pages at a 1,000-character limit.
    fn long_body() -> String {
        (0..30)
            .map(|index| {
                format!(
                    "paragraph {index}: ünïcødé ✓ {}",
                    "word ".repeat(20).trim_end()
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// A page persisted as its exact label and text, reloaded unpaged.
    fn flattened(page: &ContextPiece) -> ContextPiece {
        piece(&page.label(), &page.text())
    }

    #[test]
    fn split_unsplit_preserves_label_and_body() {
        let pieces = split_context_piece("rules", "short body ✓", 1_000).unwrap();
        assert_eq!(pieces, vec![piece("rules", "short body ✓")]);
        assert_eq!(pieces[0].label(), "rules");
        assert_eq!(pieces[0].text(), "short body ✓");
    }

    #[test]
    fn split_pages_fit_and_preserve_entire_body() {
        let body = long_body();
        let pages = split_context_piece("rules", &body, 1_000).unwrap();
        assert!(pages.len() > 1, "{pages:?}");
        for (index, page) in pages.iter().enumerate() {
            assert_eq!(page.part, "rules");
            assert_eq!(page.number, index + 1);
            assert_eq!(page.total, pages.len());
            assert!(
                page.text().chars().count() <= page_room(1_000),
                "page {} leaves no room for the continuation",
                page.number
            );
        }
        let rejoined: String = pages.iter().map(|page| page.body.as_str()).collect();
        assert_eq!(rejoined, body);
    }

    #[test]
    fn staged_ships_ordered_ids_even_with_equal_labels() {
        let pieces = [
            staged("id-b", "rules", "alpha"),
            staged("id-a", "rules", "beta"),
        ];
        assert_eq!(
            render_staged_context(&pieces, 0, 1_000),
            Ok(delivery("alpha\n\nbeta", &["id-b", "id-a"]))
        );
    }

    #[test]
    fn staged_defers_first_nonfit_and_all_later() {
        let (first, second, third) = ("x".repeat(10), "y".repeat(300), "z".repeat(5));
        let pieces = [
            staged("a", "first", &first),
            staged("b", "second", &second),
            staged("c", "third", &third),
        ];
        // `third` alone would fit; it never overtakes the deferred `second`.
        let expected = format!("{first}\n\ncontext continues on the next delivery: second, third");
        assert_eq!(
            render_staged_context(&pieces, 0, 200),
            Ok(delivery(&expected, &["a"]))
        );
    }

    #[test]
    fn staged_flattened_page_roundtrip_no_repage() {
        let limit = 1_000;
        let pages = page("rules", &long_body(), limit, 1).unwrap();
        let pieces: Vec<_> = pages
            .iter()
            .map(|page| (format!("page-{}", page.number), flattened(page)))
            .collect();
        let rendered = render_staged_context(&pieces, 0, limit).unwrap();
        let shipped = rendered.shipped_ids.len();
        assert!(shipped >= 1 && shipped < pieces.len(), "{rendered:?}");
        let ids: Vec<_> = pieces[..shipped].iter().map(|(id, _)| id.clone()).collect();
        assert_eq!(rendered.shipped_ids, ids);
        let remaining: VecDeque<_> = pieces[shipped..]
            .iter()
            .map(|(_, staged_piece)| piece(&staged_piece.part, &staged_piece.body))
            .collect();
        let body = pieces[..shipped]
            .iter()
            .map(|(_, staged_piece)| staged_piece.body.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let expected = format!("{body}\n\n{}", continuation(&remaining, 0, limit));
        assert_eq!(rendered.text, expected);
        // Each shipped page carries its own header once; nothing is paged again.
        assert_eq!(rendered.text.matches("[rules (page ").count(), shipped);
        assert!(rendered.text.chars().count() <= limit);
    }

    #[test]
    fn staged_continuation_names_remaining_without_clipping() {
        let rest = "y".repeat(300);
        let mut pieces = vec![staged("a", "head", "ok")];
        pieces.extend((0..5).map(|index| {
            staged(
                &format!("r{index}"),
                &format!("remaining-label-{index:02}-abcde"),
                &rest,
            )
        }));
        // A 200-character limit leaves a 50-character label budget: two whole labels fit,
        // the third is counted, never cut.
        let expected = "ok\n\ncontext continues on the next delivery: \
                        remaining-label-00-abcde, remaining-label-01-abcde (+3 more)";
        assert_eq!(
            render_staged_context(&pieces, 0, 200),
            Ok(delivery(expected, &["a"]))
        );
    }

    #[test]
    fn staged_impossible_budget_never_loses_text() {
        let pieces = [staged("a", "rules", &"x".repeat(500))];
        let rendered = render_staged_context(&pieces, 0, 100);
        assert!(
            matches!(rendered, Err(ContextError::InsufficientPageRoom(_))),
            "{rendered:?}"
        );
    }

    #[test]
    fn staged_withheld_pages_get_breadcrumb_without_ack() {
        let prefix = "context continues on the next delivery: ";
        assert_eq!(
            render_staged_context(&[staged("a", "first", "alpha")], 3, 1_000),
            Ok(delivery(&format!("alpha\n\n{prefix}(+3 more)"), &["a"]))
        );
        let big = "y".repeat(2_000);
        assert_eq!(
            render_staged_context(
                &[staged("a", "first", "alpha"), staged("b", "second", &big)],
                2,
                1_000,
            ),
            Ok(delivery(
                &format!("alpha\n\n{prefix}second (+2 more)"),
                &["a"]
            ))
        );
        assert_eq!(
            render_staged_context(&[], 2, 1_000),
            Ok(delivery(&format!("{prefix}(+2 more)"), &[]))
        );
    }

    #[test]
    fn staged_withheld_only_tiny_budget_is_refused() {
        let rendered = render_staged_context(&[], 2, 10);
        assert!(
            matches!(rendered, Err(ContextError::InsufficientPageRoom(_))),
            "{rendered:?}"
        );
    }
}
