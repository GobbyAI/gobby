//! Click's unknown-option suggestion, shared by every operator verb.
//!
//! Click 8.4.2 (`click/parser.py` `_match_long_opt`, `click/exceptions.py` `NoSuchOption`) reports
//! an unknown `--option` with `difflib.get_close_matches(option, long_options)` (n = 3, cutoff 0.6).
//! [`close_matches`] ports that function and the `SequenceMatcher` parts it uses, on characters as
//! Python indexes a `str`.

use std::collections::HashMap;

/// `get_close_matches` keeps a candidate whose similarity reaches this ratio.
const CUTOFF: f64 = 0.6;
/// `get_close_matches` returns at most this many candidates.
const MAX_MATCHES: usize = 3;
/// `SequenceMatcher` drops popular elements from a word of at least this many characters.
const AUTOJUNK_MIN_LENGTH: usize = 200;

/// Click's `No such option` message for `option`, with its suggestion when one applies.
///
/// Only a `--` option gets a suggestion: Click matches a single-dash token as short options.
pub(crate) fn no_such_option(option: &str, long_options: &[&str]) -> String {
    let message = format!("No such option '{option}'.");
    if !option.starts_with("--") {
        return message;
    }
    message + &suggestion(option, long_options)
}

/// The words that Click adds after its message about an unknown `word`, with their leading space,
/// or nothing when no possibility is close.
pub(crate) fn suggestion(word: &str, possibilities: &[&str]) -> String {
    let mut matches = close_matches(word, possibilities);
    match matches.as_slice() {
        [] => String::new(),
        [only] => format!(" Did you mean '{only}'?"),
        _ => {
            matches.sort_unstable();
            let quoted: Vec<String> = matches.iter().map(|name| format!("'{name}'")).collect();
            format!(" (Did you mean one of: {}?)", quoted.join(", "))
        }
    }
}

/// The long options close to `word`, best first, as `difflib.get_close_matches` returns them.
pub(crate) fn close_matches<'a>(word: &str, possibilities: &[&'a str]) -> Vec<&'a str> {
    let word_length = word.chars().count();
    let lengths: Vec<usize> = possibilities
        .iter()
        .map(|candidate| candidate.chars().count())
        .collect();
    // `real_quick_ratio` is difflib's first gate and bounds the other ratios from above. When no
    // candidate passes it, nothing can match, so a long word is never indexed.
    if !lengths
        .iter()
        .any(|&length| reaches_cutoff(length.min(word_length), length + word_length))
    {
        return Vec::new();
    }
    let word: Vec<char> = word.chars().collect();
    let index = WordIndex::new(&word);
    let mut scored: Vec<(f64, &'a str)> = Vec::new();
    for (&candidate, &length) in possibilities.iter().zip(&lengths) {
        let total = length + word_length;
        if !reaches_cutoff(length.min(word_length), total) {
            continue;
        }
        let candidate_chars: Vec<char> = candidate.chars().collect();
        if !reaches_cutoff(index.quick_matches(&candidate_chars), total) {
            continue;
        }
        let score = ratio(index.matching_characters(&candidate_chars), total);
        if score >= CUTOFF {
            scored.push((score, candidate));
        }
    }
    // `heapq.nlargest` over `(score, candidate)` tuples: a tie goes to the larger candidate.
    scored.sort_by(|left, right| right.0.total_cmp(&left.0).then_with(|| right.1.cmp(left.1)));
    scored.truncate(MAX_MATCHES);
    scored.into_iter().map(|(_, candidate)| candidate).collect()
}

/// difflib's `_calculate_ratio`.
fn ratio(matches: usize, length: usize) -> f64 {
    if length == 0 {
        return 1.0;
    }
    2.0 * matches as f64 / length as f64
}

fn reaches_cutoff(matches: usize, length: usize) -> bool {
    ratio(matches, length) >= CUTOFF
}

/// `SequenceMatcher` state for its second sequence, the word: `b2j` and `fullbcount`.
struct WordIndex<'w> {
    word: &'w [char],
    /// Where each character occurs, popular characters removed (`b2j`).
    positions: HashMap<char, Vec<usize>>,
    /// How often each character occurs, popular characters included (`fullbcount`).
    counts: HashMap<char, usize>,
}

impl<'w> WordIndex<'w> {
    /// `__chain_b` with no junk predicate and `autojunk` on.
    fn new(word: &'w [char]) -> Self {
        let mut positions: HashMap<char, Vec<usize>> = HashMap::new();
        let mut counts: HashMap<char, usize> = HashMap::new();
        for (position, &character) in word.iter().enumerate() {
            positions.entry(character).or_default().push(position);
            *counts.entry(character).or_default() += 1;
        }
        if word.len() >= AUTOJUNK_MIN_LENGTH {
            let popular_above = word.len() / 100 + 1;
            positions.retain(|_, found| found.len() <= popular_above);
        }
        Self {
            word,
            positions,
            counts,
        }
    }

    /// The match count behind `quick_ratio`: shared characters, counted as a multiset.
    fn quick_matches(&self, candidate: &[char]) -> usize {
        let mut available: HashMap<char, isize> = HashMap::new();
        let mut matches = 0;
        for &character in candidate {
            let left = match available.get(&character) {
                Some(&left) => left,
                None => self
                    .counts
                    .get(&character)
                    .map_or(0, |&count| count as isize),
            };
            available.insert(character, left - 1);
            if left > 0 {
                matches += 1;
            }
        }
        matches
    }

    /// The match count behind `ratio`: the total size of `get_matching_blocks`.
    fn matching_characters(&self, candidate: &[char]) -> usize {
        let mut queue = vec![(0, candidate.len(), 0, self.word.len())];
        let mut matches = 0;
        while let Some((alo, ahi, blo, bhi)) = queue.pop() {
            let (i, j, size) = self.longest_match(candidate, alo, ahi, blo, bhi);
            if size == 0 {
                continue;
            }
            matches += size;
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + size < ahi && j + size < bhi {
                queue.push((i + size, ahi, j + size, bhi));
            }
        }
        matches
    }

    /// `find_longest_match` over `candidate[alo..ahi]` and `word[blo..bhi]`.
    fn longest_match(
        &self,
        candidate: &[char],
        alo: usize,
        ahi: usize,
        blo: usize,
        bhi: usize,
    ) -> (usize, usize, usize) {
        let word = self.word;
        let (mut best_i, mut best_j, mut best_size) = (alo, blo, 0);
        let mut run_ending_at: HashMap<usize, usize> = HashMap::new();
        for (i, character) in candidate.iter().enumerate().take(ahi).skip(alo) {
            let mut next: HashMap<usize, usize> = HashMap::new();
            for &j in self.positions.get(character).into_iter().flatten() {
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let size = j
                    .checked_sub(1)
                    .and_then(|previous| run_ending_at.get(&previous))
                    .copied()
                    .unwrap_or(0)
                    + 1;
                next.insert(j, size);
                if size > best_size {
                    (best_i, best_j, best_size) = (i + 1 - size, j + 1 - size, size);
                }
            }
            run_ending_at = next;
        }
        // Popular characters are not junk, so the match grows over them here. With no junk
        // predicate, difflib's two junk-extension loops never run.
        while best_i > alo && best_j > blo && candidate[best_i - 1] == word[best_j - 1] {
            best_i -= 1;
            best_j -= 1;
            best_size += 1;
        }
        while best_i + best_size < ahi
            && best_j + best_size < bhi
            && candidate[best_i + best_size] == word[best_j + best_size]
        {
            best_size += 1;
        }
        (best_i, best_j, best_size)
    }
}

#[cfg(test)]
#[path = "../../tests/option_suggestion.rs"]
mod tests;
