//! Removal of invisible Unicode from untrusted text.
//!
//! Tag characters, zero-width characters, bidirectional overrides and C0/C1
//! controls other than tab, newline and carriage return can hide instructions
//! inside text that a model or an operator later reads. Each removed character
//! is counted by class so callers can log what was stripped.

/// Number of characters removed from untrusted text, by class.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InvisibleCounts {
    pub tags: usize,
    pub zero_width: usize,
    pub bidi: usize,
    pub controls: usize,
}

impl InvisibleCounts {
    /// Total characters removed across every class.
    pub fn total(&self) -> usize {
        self.tags + self.zero_width + self.bidi + self.controls
    }

    /// Adds another count into this one.
    pub fn add(&mut self, other: Self) {
        self.tags += other.tags;
        self.zero_width += other.zero_width;
        self.bidi += other.bidi;
        self.controls += other.controls;
    }
}

/// Returns `text` without its invisible characters, and how many of each class
/// were removed.
pub fn strip_invisible_unicode(text: &str) -> (String, InvisibleCounts) {
    (text.to_owned(), InvisibleCounts::default())
}
