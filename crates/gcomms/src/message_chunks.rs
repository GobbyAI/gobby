//! Splits a long message at spaces, as Python's `chunk_message` does
//! (`src/gobby/communications/adapters/base.py:371-404`).

use std::num::NonZeroUsize;

use crate::telegram_formatting::{py_lstrip_chars, py_rstrip_chars};

/// The parts of `content`, each at most `limit` characters. A word longer than the limit is
/// cut. Lengths count characters, as Python's `len` does, and trimming uses Python's
/// whitespace.
pub fn chunk_message(content: &str, limit: NonZeroUsize) -> Vec<String> {
    let limit = limit.get();
    let chars: Vec<char> = content.chars().collect();
    if chars.len() <= limit {
        return vec![content.to_owned()];
    }
    let mut chunks = Vec::new();
    let mut rest = chars.as_slice();
    while !rest.is_empty() {
        if rest.len() <= limit {
            chunks.push(rest.iter().collect());
            break;
        }
        // At the limit when a space follows it, else at the last space before it.
        let split = if rest[limit] == ' ' {
            limit
        } else {
            rest[..limit]
                .iter()
                .rposition(|&ch| ch == ' ')
                .unwrap_or(limit)
        };
        let chunk = py_rstrip_chars(&rest[..split]);
        if chunk.is_empty() {
            chunks.push(rest[..limit].iter().collect());
            rest = &rest[limit..];
        } else {
            chunks.push(chunk.iter().collect());
            rest = py_lstrip_chars(&rest[split..]);
        }
    }
    chunks
}
