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
/// were removed. TAB, LF and CR are kept (`src/gobby/prompts/rendering.py:13-18`).
pub fn strip_invisible_unicode(text: &str) -> (String, InvisibleCounts) {
    let mut counts = InvisibleCounts::default();
    let cleaned = text
        .chars()
        .filter(|c| {
            let code = u32::from(*c);
            let bucket = match code {
                0xE0000..=0xE007F => &mut counts.tags,
                0x200B..=0x200D | 0x2060 | 0xFEFF => &mut counts.zero_width,
                0x202A..=0x202E | 0x2066..=0x2069 => &mut counts.bidi,
                0x00..=0x08 | 0x0B | 0x0C | 0x0E..=0x1F | 0x7F..=0x9F => &mut counts.controls,
                _ => return true,
            };
            *bucket += 1;
            false
        })
        .collect();
    (cleaned, counts)
}
