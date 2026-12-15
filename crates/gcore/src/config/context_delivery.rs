//! Shared context paging budgets used by config validation and ingress delivery.

use std::sync::OnceLock;

/// Maximum number of characters in a context label.
pub const MAX_CONTEXT_LABEL_CHARS: usize = 200;
const PAGE_NUMBER_DIGITS: usize = 6;
const CONTINUATION_LABEL_BUDGET: usize = 400;
/// Prefix of the breadcrumb that describes remaining context.
pub const CONTINUATION_PREFIX: &str = "context continues on the next delivery: ";

/// Maximum space for whole labels in the continuation breadcrumb.
pub fn label_budget(limit: usize) -> usize {
    (limit / 4).clamp(1, CONTINUATION_LABEL_BUDGET)
}

/// Space for one page after reserving the continuation breadcrumb.
pub fn page_room(limit: usize) -> usize {
    let reserve = CONTINUATION_PREFIX.len() + label_budget(limit) + " (+999999 more)".len();
    limit.saturating_sub(reserve + "\n\n".len())
}

/// Smallest budget that fits the longest page header and some content.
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
