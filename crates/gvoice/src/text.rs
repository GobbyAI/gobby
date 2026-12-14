//! Text preparation for speech synthesis.

use std::borrow::Cow;
use std::sync::LazyLock;

use fancy_regex::{Regex as FancyRegex, RegexBuilder as FancyRegexBuilder};
use regex::Regex;

// Python's Unicode whitespace includes four information separators beyond Unicode White_Space.
const WHITESPACE: &str = r"[\s\x1c-\x1f]";

fn is_whitespace(character: char) -> bool {
    character.is_whitespace() || matches!(character, '\u{001c}'..='\u{001f}')
}

enum Pattern {
    Regular(Regex),
    Lookaround(FancyRegex),
}

impl Pattern {
    fn compile(source: &str) -> Self {
        let source = source.replace(r"\s", WHITESPACE);
        match Regex::new(&source) {
            Ok(regex) => Self::Regular(regex),
            Err(_) => Self::Lookaround(
                // The three lookaround rules use fixed-width checks and no unbounded repeats.
                FancyRegexBuilder::new(&source)
                    .backtrack_limit(usize::MAX)
                    .build()
                    .expect("fixed speech pattern must compile"),
            ),
        }
    }

    fn replace<'a>(&self, text: &'a str, replacement: &str) -> Cow<'a, str> {
        match self {
            Self::Regular(regex) => regex.replace_all(text, replacement),
            Self::Lookaround(regex) => replace_lookaround(regex, text, |_| replacement),
        }
    }

    fn replace_hash_number<'a>(&self, text: &'a str) -> Cow<'a, str> {
        match self {
            Self::Regular(regex) => regex.replace_all(text, |captures: &regex::Captures<'_>| {
                hash_number_replacement(text, captures.get(0).map_or(0, |found| found.start()))
            }),
            Self::Lookaround(regex) => {
                replace_lookaround(regex, text, |start| hash_number_replacement(text, start))
            }
        }
    }
}

// The fixed lookarounds need only the adjacent character and use literal replacements.
// Keep the original text if the engine reports an error instead of publishing a partial rewrite.
fn replace_lookaround<'a, 'b>(
    regex: &FancyRegex,
    text: &'a str,
    replacement: impl Fn(usize) -> &'b str,
) -> Cow<'a, str> {
    let mut output = String::new();
    let mut previous_end = 0;
    for found in regex.find_iter(text) {
        let Ok(found) = found else {
            return Cow::Borrowed(text);
        };
        if previous_end == 0 {
            output.reserve(text.len());
        }
        output.push_str(&text[previous_end..found.start()]);
        output.push_str(replacement(found.start()));
        previous_end = found.end();
    }
    if previous_end == 0 {
        return Cow::Borrowed(text);
    }
    output.push_str(&text[previous_end..]);
    Cow::Owned(output)
}

fn hash_number_replacement(text: &str, start: usize) -> &'static str {
    match text[..start].chars().next_back() {
        None | Some('(' | '[' | '{') => "number ",
        Some(character) if is_whitespace(character) => "number ",
        Some(_) => " number ",
    }
}

static MARKUP: LazyLock<[(Pattern, &str); 8]> = LazyLock::new(|| {
    [
        (r"!\[[^\]]*\]\([^)]+\)", " "),
        (r"\[([^\]]+)\]\([^)]+\)", "$1"),
        (r"(?m)^\s*```[A-Za-z0-9_-]*\s*$", " "),
        (r"(?m)^\s{0,3}#{1,6}\s+", ""),
        (r"(?m)^\s{0,3}>\s?", ""),
        (r"(?m)^\s*[-+*]\s+", ""),
        (r"(?m)^\s*\d+[.)]\s+", ""),
        (r"(?i)\[[ x]\]\s*", ""),
    ]
    .map(|(pattern, replacement)| (Pattern::compile(pattern), replacement))
});
static HASH_NUMBER: LazyLock<Pattern> = LazyLock::new(|| Pattern::compile(r"#(?=\d)"));
static SYMBOLS: LazyLock<[(Pattern, &str); 7]> = LazyLock::new(|| {
    [
        (r"[*_`~]+", " "),
        (r"(?<![A-Za-z0-9])'|'(?![A-Za-z0-9])", ""),
        (r#"""#, ""),
        (r"[\[\]{}<>]", " "),
        (r"[\\/|]", " "),
        (r"[@$^=]+", " "),
        (
            r"(?i)(?<![A-Za-z0-9İıſK])(?:ok|o[.]k[.]?)(?![A-Za-z0-9İıſK])",
            "okay",
        ),
    ]
    .map(|(pattern, replacement)| (Pattern::compile(pattern), replacement))
});
static SPACE: LazyLock<Pattern> = LazyLock::new(|| Pattern::compile(r"\s+"));
static SPACE_BEFORE_PUNCTUATION: LazyLock<Pattern> =
    LazyLock::new(|| Pattern::compile(r"\s+([.,!?;:])"));

fn apply_patterns(mut text: String, patterns: &[(Pattern, &str)]) -> String {
    for (pattern, replacement) in patterns {
        if let Cow::Owned(rewritten) = pattern.replace(&text, replacement) {
            text = rewritten;
        }
    }
    text
}

/// Normalize assistant text into its spoken form for speech synthesis.
pub fn normalize_tts_text(text: &str) -> String {
    let translated = text
        .chars()
        .map(|character| match character {
            '\u{2018}'..='\u{201b}' => '\'',
            '\u{201c}'..='\u{201f}' => '"',
            _ => character,
        })
        .collect();
    let mut spoken = apply_patterns(translated, MARKUP.as_slice());
    if let Cow::Owned(rewritten) = HASH_NUMBER.replace_hash_number(&spoken) {
        spoken = rewritten;
    }
    let spoken = spoken.replace('&', " and ").replace('%', " percent");
    let spoken = apply_patterns(spoken, SYMBOLS.as_slice()).replace('#', " ");
    let spoken = SPACE.replace(&spoken, " ");
    SPACE_BEFORE_PUNCTUATION
        .replace(&spoken, "$1")
        .trim_matches(is_whitespace)
        .to_owned()
}

static SENTENCE_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"[.!?]{WHITESPACE}+")).expect("fixed sentence pattern must compile")
});
static CLAUSE_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"([,;:—–])(?:{WHITESPACE}+|$)"))
        .expect("fixed clause pattern must compile")
});
const MAX_BUFFER_MULTIPLIER: usize = 4;

/// Collect text fragments into chunks for speech synthesis.
pub struct SentenceBuffer {
    pending: String,
    min_length: usize,
    max_chunk_chars: usize,
}

impl SentenceBuffer {
    /// Create an empty buffer with minimum sentence and maximum chunk lengths in characters.
    pub fn new(min_length: usize, max_chunk_chars: usize) -> Self {
        Self {
            pending: String::new(),
            min_length,
            max_chunk_chars,
        }
    }

    /// Accept a text fragment and return the chunks ready for synthesis.
    pub fn feed(&mut self, fragment: &str) -> Vec<String> {
        if fragment.is_empty() {
            return Vec::new();
        }

        // Only the last old character can pair with whitespace in the new fragment.
        let scan_start = self
            .pending
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index);
        self.pending.push_str(fragment);

        let mut chunks = Vec::new();
        let mut carry = String::new();
        let mut remainder_start = 0;
        for boundary in SENTENCE_END.find_iter(&self.pending[scan_start..]) {
            let punctuation_end = scan_start + boundary.start() + 1;
            let sentence =
                self.pending[remainder_start..punctuation_end].trim_matches(is_whitespace);
            remainder_start = scan_start + boundary.end();
            append_piece(&mut carry, sentence);
            if carry.chars().count() >= self.min_length {
                chunks.extend(self.split_text(&carry));
                carry.clear();
            }
        }

        if remainder_start != 0 {
            if carry.is_empty() {
                drop(self.pending.drain(..remainder_start));
            } else {
                append_piece(
                    &mut carry,
                    self.pending[remainder_start..].trim_matches(is_whitespace),
                );
                self.pending = carry;
            }
        }
        chunks.extend(self.force_emit_prefix());
        chunks
    }

    /// Return the remaining chunks and clear the buffer.
    pub fn flush(&mut self) -> Vec<String> {
        let pending = std::mem::take(&mut self.pending);
        self.split_text(&pending)
    }

    fn force_emit_prefix(&mut self) -> Vec<String> {
        let pending_chars = self.pending.chars().count();
        let max_buffer_chars = self.max_chunk_chars.saturating_mul(MAX_BUFFER_MULTIPLIER);
        if pending_chars <= max_buffer_chars {
            return Vec::new();
        }

        let prefix_chars = self.max_chunk_chars.max(pending_chars - max_buffer_chars);
        let mut suffix = self.pending.char_indices().skip(prefix_chars).peekable();
        let fallback = suffix
            .peek()
            .map_or(self.pending.len(), |&(index, _)| index);
        let split_at = suffix
            .take(self.max_chunk_chars)
            .find(|&(_, character)| is_whitespace(character))
            .map_or(fallback, |(index, character)| index + character.len_utf8());

        let chunks = self.split_text(&self.pending[..split_at]);
        let trimmed_remainder = self.pending[split_at..].trim_start_matches(is_whitespace);
        let remainder_offset = self.pending.len() - trimmed_remainder.len();
        drop(self.pending.drain(..remainder_offset));
        chunks
    }

    fn split_text(&self, text: &str) -> Vec<String> {
        let text = text.trim_matches(is_whitespace);
        if text.is_empty() {
            return Vec::new();
        }
        if text.chars().count() <= self.max_chunk_chars {
            return vec![text.to_owned()];
        }

        let mut chunks = Vec::new();
        let mut current = String::new();
        let mut start = 0;
        for boundary in CLAUSE_END.captures_iter(text) {
            // The first capture is the clause punctuation, without trailing whitespace.
            let punctuation = boundary.get(1).expect("clause punctuation is required");
            let clause = text[start..punctuation.end()].trim_matches(is_whitespace);
            self.pack_clause(clause, &mut current, &mut chunks);
            start = boundary.get(0).map_or(start, |found| found.end());
        }
        self.pack_clause(
            text[start..].trim_matches(is_whitespace),
            &mut current,
            &mut chunks,
        );
        if !current.is_empty() {
            chunks.push(current);
        }
        chunks
    }

    fn pack_clause(&self, clause: &str, current: &mut String, chunks: &mut Vec<String>) {
        if clause.is_empty() {
            return;
        }
        if clause.chars().count() > self.max_chunk_chars {
            if !current.is_empty() {
                chunks.push(std::mem::take(current));
            }
            let mut words = String::new();
            for word in clause.split(is_whitespace).filter(|word| !word.is_empty()) {
                self.pack_piece(word, &mut words, chunks);
            }
            if !words.is_empty() {
                chunks.push(words);
            }
        } else {
            self.pack_piece(clause, current, chunks);
        }
    }

    fn pack_piece(&self, piece: &str, current: &mut String, chunks: &mut Vec<String>) {
        let piece_chars = piece.chars().count();
        if !current.is_empty() && current.chars().count() + 1 + piece_chars > self.max_chunk_chars {
            chunks.push(std::mem::take(current));
        }
        if piece_chars > self.max_chunk_chars {
            chunks.push(piece.to_owned());
        } else {
            append_piece(current, piece);
        }
    }
}

fn append_piece(destination: &mut String, piece: &str) {
    if !piece.is_empty() {
        if !destination.is_empty() {
            destination.push(' ');
        }
        destination.push_str(piece);
    }
}
