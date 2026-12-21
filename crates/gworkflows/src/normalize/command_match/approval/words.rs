//! Bounded matching of one shell word against the protected words.
//!
//! A word is read into characters that remember whether they can still be syntax, and an
//! expansion is one symbolic wildcard. Each brace alternative carries a set of offsets into
//! the target, never an expanded string.

use std::sync::LazyLock;

use gobby_core::tool_results::envelope::fnmatch::fnmatchcase;
use regex::Regex;

use super::{Guarded, MAX_DEPTH, Unreadable};
use crate::normalize::ansi_c::opens_ansi_c_quote;

const TARGETS: [&str; 2] = ["gobby", "approve-dirty-paths"];
/// The longest brace body read as a range, in characters.
const RANGE_LIMIT: usize = 64;

// zsh recognizes ranges after removing quotes and escapes on their components.
static NUMBER_RANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A-?\p{Nd}+\.\.-?\p{Nd}+(?:\.\.-?\p{Nd}+)?\z").expect("number range pattern")
});
/// A double-quoted expansion that can still yield one word per element: `"$@"`, `"${a[@]}"`,
/// and any indirect `"${!a}"`, since `a` may name `arr[@]` or `@` (`_SPLITTING_EXPANSION`).
static SPLITTING_EXPANSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$(?:@|\{(?:!|@|\w+(?:\[@\]|@)))").expect("splitting expansion pattern")
});
static CHARACTER_RANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A(.)\.\.(.)(?:\.\.-?(\p{Nd}+))?\z").expect("character range pattern")
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Symbol {
    Literal(char),
    /// An expansion, whose value is unknown.
    Expansion,
}

/// One character of a word after quote removal. An inactive one was quoted or escaped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Character {
    symbol: Symbol,
    active: bool,
}

impl Character {
    fn is(self, ch: char) -> bool {
        self.symbol == Symbol::Literal(ch)
    }

    fn is_active(self, set: &str) -> bool {
        self.active && matches!(self.symbol, Symbol::Literal(ch) if set.contains(ch))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Quote {
    Single,
    Double,
    AnsiC,
}

impl Quote {
    /// Whether expansions stay literal inside this quote.
    fn is_literal(self) -> bool {
        matches!(self, Self::Single | Self::AnsiC)
    }

    fn closes(self, ch: char) -> bool {
        ch == if self == Self::Double { '"' } else { '\'' }
    }

    fn opened_by(ch: char) -> Option<Self> {
        match ch {
            '\'' => Some(Self::Single),
            '"' => Some(Self::Double),
            _ => None,
        }
    }
}

fn starts(raw: &[char], index: usize, needle: [char; 2]) -> bool {
    raw.get(index..)
        .is_some_and(|rest| rest.starts_with(&needle))
}

fn opens_expansion(raw: &[char], index: usize) -> bool {
    raw[index] == '`' || starts(raw, index, ['$', '{']) || starts(raw, index, ['$', '('])
}

/// Consume a balanced expansion without evaluating it: the index after it, and whether a
/// brace group opens outside any nested shell code. `None` is an expansion that never closes.
fn expansion_span(raw: &[char], mut index: usize) -> Guarded<Option<(usize, bool)>> {
    let backtick = raw[index] == '`';
    let closer = match raw.get(index + 1) {
        _ if backtick => '`',
        Some('{') => '}',
        _ => ')',
    };
    let mut contexts: Vec<(char, Option<Quote>)> = vec![(closer, None)];
    let mut brace_group = false;
    let mut quote: Option<Quote> = None;
    index += if backtick { 1 } else { 2 };
    while index < raw.len() {
        let ch = raw[index];
        if ch == '\\' && quote != Some(Quote::Single) {
            index += 2;
            continue;
        }
        if quote.is_some_and(Quote::is_literal) {
            if ch == '\'' {
                quote = None;
            }
        } else if quote.is_none() && opens_ansi_c_quote(raw, index)? {
            quote = Some(Quote::AnsiC);
            index += 2;
            continue;
        } else if starts(raw, index, ['$', '{']) {
            contexts.push(('}', quote.take()));
            index += 2;
            continue;
        } else if matches!(ch, '$' | '<' | '>') && raw.get(index + 1) == Some(&'(') {
            contexts.push((')', quote.take()));
            index += 2;
            continue;
        } else if quote.is_none() && contexts.last().is_some_and(|&(closer, _)| closer == ch) {
            quote = contexts.pop().and_then(|(_, outer)| outer);
            if contexts.is_empty() {
                return Ok(Some((index + 1, brace_group)));
            }
        } else if ch == '`' {
            contexts.push(('`', quote.take()));
        } else if quote.is_none() && ch == '{' {
            brace_group |= contexts.iter().all(|&(closer, _)| closer == '}');
            contexts.push(('}', None));
        } else if quote.is_none()
            && ch == '('
            && contexts.last().is_some_and(|&(closer, _)| closer == ')')
        {
            contexts.push((')', None));
        } else if quote.is_some_and(|open| open.closes(ch)) {
            quote = None;
        } else if quote.is_none() {
            quote = Quote::opened_by(ch);
        }
        index += 1;
    }
    Ok(None)
}

/// Remove shell quoting, keeping which characters can be syntax. An expansion becomes one
/// `expansion` symbol, active when it is unquoted or `quoted_expansions` is set.
fn read(raw: &str, expansion: Symbol, quoted_expansions: bool) -> Guarded<Vec<Character>> {
    let raw: Vec<char> = raw.chars().collect();
    let mut result = Vec::new();
    let mut quote: Option<Quote> = None;
    let mut index = 0;
    while index < raw.len() {
        let ch = raw[index];
        let next = raw.get(index + 1).copied();
        if quote != Some(Quote::Single) {
            if ch == '\\'
                && let Some(escaped) = next
                && (quote.is_none() || "$`\"\\\n".contains(escaped))
            {
                if escaped != '\n' {
                    result.push(Character {
                        symbol: Symbol::Literal(escaped),
                        active: false,
                    });
                }
                index += 2;
                continue;
            }
            let end = if opens_expansion(&raw, index) {
                Some(expansion_span(&raw, index)?.ok_or(Unreadable)?.0)
            } else if ch == '$' {
                parameter_end(&raw, index + 1)
            } else {
                None
            };
            if let Some(end) = end {
                result.push(Character {
                    symbol: expansion,
                    active: quote.is_none() || quoted_expansions,
                });
                index = end;
                continue;
            }
        }
        if quote.is_some_and(|open| open.closes(ch)) {
            quote = None;
        } else if quote.is_none() && Quote::opened_by(ch).is_some() {
            quote = Quote::opened_by(ch);
        } else {
            let expands = quoted_expansions && quote == Some(Quote::Double) && "$`".contains(ch);
            result.push(Character {
                symbol: Symbol::Literal(ch),
                active: quote.is_none() || expands,
            });
        }
        index += 1;
    }
    if quote.is_some() {
        return Err(Unreadable);
    }
    Ok(result)
}

fn name_character(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

/// The end of the unbraced parameter whose name starts at `start`, after its `$`.
fn parameter_end(raw: &[char], start: usize) -> Option<usize> {
    let first = *raw.get(start)?;
    if first.is_ascii_digit() || "@*#?$!-".contains(first) {
        return Some(start + 1);
    }
    let length = raw[start..]
        .iter()
        .take_while(|&&ch| name_character(ch))
        .count();
    (length > 0).then_some(start + length)
}

fn characters(raw: &str) -> Guarded<Vec<Character>> {
    read(raw, Symbol::Expansion, true)
}

/// Whether an unquoted character of `set` is in the word.
pub(super) fn has_active(raw: &str, set: &str) -> Guarded<bool> {
    Ok(characters(raw)?.iter().any(|ch| ch.is_active(set)))
}

/// Whether a word stays one field: no unquoted expansion, brace or glob character
/// (`_single_field`). An env operand is an ordinary argument, so an unquoted expansion in it
/// is split into words, any of which can become the command env runs. Quoting does not join
/// the elements of an `@` expansion. An unreadable word is not one field.
pub(super) fn single_field(raw: &str) -> bool {
    !SPLITTING_EXPANSION.is_match(raw)
        && read(raw, Symbol::Literal('$'), false)
            .is_ok_and(|characters| !characters.iter().any(|ch| ch.is_active("{}$`*?[")))
}

/// Whether a command-position word holds a brace or an expansion.
pub(super) fn slot_hazard(raw: &str, quoted_expansions: bool) -> Guarded<bool> {
    let characters = read(raw, Symbol::Literal('$'), quoted_expansions)?;
    Ok(characters.iter().any(|ch| ch.is_active("{}$`")))
}

/// Whether the word's base name, without its unquoted braces, is exactly `name`.
pub(super) fn basename_is(raw: &str, name: &str) -> Guarded<bool> {
    let mut characters = characters(raw)?;
    characters.retain(|ch| !ch.is_active("{}"));
    let base = basename(&characters);
    Ok(base.len() == name.len()
        && base
            .iter()
            .zip(name.chars())
            .all(|(have, want)| have.is(want)))
}

fn basename(characters: &[Character]) -> &[Character] {
    let start = characters
        .iter()
        .rposition(|ch| ch.is('/'))
        .map_or(0, |slash| slash + 1);
    &characters[start..]
}

/// The active syntax of a word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WordSyntax {
    Literal,
    Expansion,
    /// A brace, or syntax that cannot rule one out.
    Brace,
}

/// Find active braces and expansions; quoted literal data has neither.
pub(super) fn word_syntax(raw: &str) -> Guarded<WordSyntax> {
    let raw: Vec<char> = raw.chars().collect();
    let mut quote: Option<Quote> = None;
    let mut syntax = WordSyntax::Literal;
    let mut index = 0;
    while index < raw.len() {
        let ch = raw[index];
        if ch == '\\' && quote != Some(Quote::Single) {
            index += 2;
            continue;
        }
        if quote.is_none() && opens_ansi_c_quote(&raw, index)? {
            quote = Some(Quote::AnsiC);
            index += 2;
            continue;
        }
        if !quote.is_some_and(Quote::is_literal) {
            if opens_expansion(&raw, index) {
                match expansion_span(&raw, index)? {
                    Some((end, false)) => index = end,
                    Some((_, true)) | None => return Ok(WordSyntax::Brace),
                }
                syntax = WordSyntax::Expansion;
                continue;
            }
            if ch == '$' && parameter_end(&raw, index + 1).is_some() {
                syntax = WordSyntax::Expansion;
            }
        }
        if quote.is_some_and(|open| open.closes(ch)) {
            quote = None;
        } else if quote.is_none() {
            if matches!(ch, '{' | '}') {
                return Ok(WordSyntax::Brace);
            }
            quote = Quote::opened_by(ch);
        }
        index += 1;
    }
    Ok(if quote.is_some() {
        WordSyntax::Brace
    } else {
        syntax
    })
}

/// Whether the word can expand to a protected base name.
pub(super) fn protected_word(raw: &str, data_operand: bool) -> Guarded<bool> {
    let syntax = word_syntax(raw)?;
    if syntax == WordSyntax::Literal {
        return Ok(false);
    }
    let characters = characters(raw)?;
    if syntax == WordSyntax::Expansion {
        // An expanded directory cannot turn a literal base name into a protected word, so
        // only a base name that mixes a wildcard with other text is matched.
        let wildcard = |ch: &Character| ch.symbol == Symbol::Expansion || ch.is_active("*");
        let base = basename(&characters);
        if !base.iter().any(wildcard) || base.iter().all(wildcard) {
            return Ok(false);
        }
    }
    if characters.iter().any(|ch| ch.is_active("$`()")) {
        return Err(Unreadable);
    }
    for target in TARGETS {
        if Matcher::new(&characters, target, data_operand).matches()? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// An active brace pair: its closing index and its own commas.
struct Group {
    close: usize,
    commas: Vec<usize>,
    /// Another brace opens inside it.
    nested: bool,
}

fn groups(characters: &[Character]) -> Vec<Option<Group>> {
    let mut groups: Vec<Option<Group>> = characters.iter().map(|_| None).collect();
    let mut stack: Vec<(usize, Vec<usize>, bool)> = Vec::new();
    for (index, ch) in characters.iter().enumerate() {
        if ch.is_active("{") {
            if let Some((_, _, nested)) = stack.last_mut() {
                *nested = true;
            }
            stack.push((index, Vec::new(), false));
        } else if ch.is_active(",") {
            if let Some((_, commas, _)) = stack.last_mut() {
                commas.push(index);
            }
        } else if ch.is_active("}")
            && let Some((opening, commas, nested)) = stack.pop()
        {
            groups[opening] = Some(Group {
                close: index,
                commas,
                nested,
            });
        }
    }
    groups
}

/// The characters a brace body without commas produces.
enum Choice<'a> {
    /// A number range. No target holds a digit.
    Numbers,
    Range {
        first: char,
        last: char,
        step: u32,
    },
    /// zsh BRACE_CCL: each character, with inclusive `x-y` spans.
    Set(&'a [Character]),
}

impl Choice<'_> {
    fn contains(&self, value: char) -> bool {
        match *self {
            Self::Numbers => false,
            Self::Range { first, last, step } => {
                (first.min(last)..=first.max(last)).contains(&value)
                    && u32::from(value)
                        .abs_diff(u32::from(first))
                        .is_multiple_of(step)
            }
            Self::Set(body) => in_brace_ccl(value, body),
        }
    }
}

fn range(body: &[Character]) -> Guarded<Option<Choice<'static>>> {
    if body.len() > RANGE_LIMIT {
        return Err(Unreadable);
    }
    let text: Option<String> = body
        .iter()
        .map(|ch| match ch.symbol {
            Symbol::Literal(ch) => Some(ch),
            Symbol::Expansion => None,
        })
        .collect();
    let Some(text) = text else {
        return Ok(None);
    };
    if NUMBER_RANGE.is_match(&text) {
        return Ok(Some(Choice::Numbers));
    }
    let Some(ends) = CHARACTER_RANGE.captures(&text) else {
        return Ok(None);
    };
    let step = match ends.get(3) {
        // Python reads every Unicode digit in a step, which no shell does.
        Some(step) if !step.as_str().is_ascii() => return Err(Unreadable),
        // A step past u32 reaches only the first character, as u32::MAX does.
        Some(step) => step.as_str().parse().unwrap_or(u32::MAX).max(1),
        None => 1,
    };
    let end = |group: usize| ends[group].chars().next().ok_or(Unreadable);
    Ok(Some(Choice::Range {
        first: end(1)?,
        last: end(2)?,
        step,
    }))
}

fn in_brace_ccl(value: char, body: &[Character]) -> bool {
    let mut index = 0;
    while let Some(ch) = body.get(index) {
        let Symbol::Literal(first) = ch.symbol else {
            return true;
        };
        let span = body.get(index + 2).filter(|_| body[index + 1].is('-'));
        let last = match span.map(|ch| ch.symbol) {
            Some(Symbol::Expansion) => return true,
            Some(Symbol::Literal(last)) => last,
            None => first,
        };
        if (first.min(last)..=first.max(last)).contains(&value) {
            return true;
        }
        index += if span.is_some() { 3 } else { 1 };
    }
    false
}

/// A set of offsets into a target, one bit each. No target reaches 31 characters.
type Offsets = u32;
const START: Offsets = 1;

struct Matcher<'a> {
    characters: &'a [Character],
    groups: Vec<Option<Group>>,
    target: Vec<char>,
    data_operand: bool,
}

impl<'a> Matcher<'a> {
    fn new(characters: &'a [Character], target: &str, data_operand: bool) -> Self {
        Self {
            characters,
            groups: groups(characters),
            target: target.chars().collect(),
            data_operand,
        }
    }

    fn matches(&self) -> Guarded<bool> {
        let reached = self.sequence(0, self.characters.len(), START, 0)?;
        Ok(reached & self.end() != 0)
    }

    /// The offset past the whole target.
    fn end(&self) -> Offsets {
        1 << self.target.len()
    }

    /// The offsets after one character that `accepts`.
    fn advance(&self, offsets: Offsets, accepts: impl Fn(char) -> bool) -> Offsets {
        self.target
            .iter()
            .enumerate()
            .filter(|&(offset, &ch)| offsets & (1 << offset) != 0 && accepts(ch))
            .fold(0, |next, (offset, _)| next | (1 << (offset + 1)))
    }

    /// Every offset at or past the first of `offsets`.
    fn onward(&self, offsets: Offsets) -> Offsets {
        match offsets {
            0 => 0,
            _ => (self.end() | (self.end() - 1)) & !((1 << offsets.trailing_zeros()) - 1),
        }
    }

    fn sequence(
        &self,
        start: usize,
        end: usize,
        mut offsets: Offsets,
        depth: usize,
    ) -> Guarded<Offsets> {
        if depth > MAX_DEPTH {
            return Err(Unreadable);
        }
        let mut index = start;
        while index < end {
            let ch = self.characters[index];
            if let Some(group) = &self.groups[index]
                && group.close > index + 1
            {
                offsets = self.group(index, group, offsets, depth)?;
                index = group.close + 1;
                continue;
            }
            offsets = match ch.symbol {
                Symbol::Literal('/') => START,
                // An expansion may supply a slash and any base name prefix, even after
                // literal directory text emptied the offsets.
                Symbol::Expansion if self.data_operand => self.onward(offsets) | (self.end() - 1),
                Symbol::Expansion => self.end() | (self.end() - 1),
                Symbol::Literal('*') if ch.active => self.onward(offsets),
                Symbol::Literal('?') if ch.active => self.advance(offsets, |_| true),
                Symbol::Literal('[') if ch.active => {
                    let (pattern, closing) = self.class(index, end)?;
                    index = closing;
                    self.advance(offsets, |value| {
                        fnmatchcase(value.encode_utf8(&mut [0; 4]), &pattern)
                    })
                }
                Symbol::Literal(literal) => self.advance(offsets, |value| value == literal),
            };
            index += 1;
        }
        Ok(offsets)
    }

    /// The offsets after the brace group that opens at `opening`.
    fn group(
        &self,
        opening: usize,
        group: &Group,
        offsets: Offsets,
        depth: usize,
    ) -> Guarded<Offsets> {
        if !group.commas.is_empty() {
            let mut reached = 0;
            let mut beginning = opening + 1;
            for &boundary in group.commas.iter().chain([&group.close]) {
                reached |= self.sequence(beginning, boundary, offsets, depth + 1)?;
                beginning = boundary + 1;
            }
            return Ok(reached);
        }
        let body = &self.characters[opening + 1..group.close];
        let choice = if group.nested { None } else { range(body)? };
        let choice = match choice {
            Some(choice) => choice,
            None if group.nested || body.iter().any(|ch| !ch.active) => return Err(Unreadable),
            None => Choice::Set(body),
        };
        let slash = if choice.contains('/') { START } else { 0 };
        Ok(self.advance(offsets, |value| choice.contains(value)) | slash)
    }

    /// The `fnmatch` pattern of the character class at `opening`, and its closing index.
    fn class(&self, opening: usize, end: usize) -> Guarded<(String, usize)> {
        let closes = |index: usize| self.characters[index].is_active("]");
        let mut closing = opening + 1;
        let mut pattern = String::from("[");
        if closing < end && (self.characters[closing].is('!') || self.characters[closing].is('^')) {
            if !self.characters[closing].active {
                return Err(Unreadable);
            }
            pattern.push('!');
            closing += 1;
        }
        // A leading closing bracket is a member in some shells.
        if closing < end && closes(closing) {
            return Err(Unreadable);
        }
        while closing < end && !closes(closing) {
            match self.characters[closing] {
                Character {
                    symbol: Symbol::Literal(ch),
                    active: true,
                } if !"{}[".contains(ch) => pattern.push(ch),
                // An expansion can supply any member; other quoted, brace or extended
                // syntax is not read.
                _ => return Err(Unreadable),
            }
            closing += 1;
        }
        if closing == end {
            return Err(Unreadable);
        }
        pattern.push(']');
        Ok((pattern, closing))
    }
}
