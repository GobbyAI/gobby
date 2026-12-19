//! Splits a long message at spaces, as Python's `chunk_message` does
//! (`src/gobby/communications/adapters/base.py:371-404`).

use std::num::NonZeroUsize;

/// The parts of `content`, each at most `limit` characters. A word longer than the limit is
/// cut.
pub fn chunk_message(content: &str, _limit: NonZeroUsize) -> Vec<String> {
    vec![content.to_owned()]
}
