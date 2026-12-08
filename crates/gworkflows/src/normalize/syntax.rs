pub(super) mod case;
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "provider masking is consumed by the next normalization pair"
    )
)]
pub(super) mod providers;

use super::ShellParseError;
use fancy_regex::Regex as FancyRegex;
use regex::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;

/// Source offsets throughout the lexer are Unicode code points. Keep byte offsets
/// alongside them so slicing and regex matches use the original UTF-8 without copying.
pub(super) struct ShellText<'a> {
    source: &'a str,
    chars: Vec<char>,
    offsets: Vec<usize>,
}

impl<'a> ShellText<'a> {
    pub(super) fn new(source: &'a str) -> Self {
        let (mut offsets, chars) = source.char_indices().unzip::<_, _, Vec<_>, Vec<_>>();
        offsets.push(source.len());
        Self {
            source,
            chars,
            offsets,
        }
    }

    pub(super) fn chars(&self) -> &[char] {
        &self.chars
    }
    pub(super) fn len(&self) -> usize {
        self.chars.len()
    }
    pub(super) fn at(&self, index: usize) -> Option<char> {
        self.chars.get(index).copied()
    }

    /// `source[start:end]` in code points, clamped as a Python slice is: an index past
    /// the end stops at the end, and `start >= end` gives the empty string.
    pub(super) fn slice(&self, start: usize, end: usize) -> &'a str {
        let end = end.min(self.len());
        let start = start.min(end);
        &self.source[self.offsets[start]..self.offsets[end]]
    }

    pub(super) fn starts(&self, index: usize, needle: &str) -> bool {
        self.offsets
            .get(index)
            .is_some_and(|&byte| self.source[byte..].starts_with(needle))
    }

    pub(super) fn find(&self, start: usize, end: usize, ch: char) -> Option<usize> {
        self.chars[start..end]
            .iter()
            .position(|&value| value == ch)
            .map(|offset| start + offset)
    }
}

pub(super) fn skip_line_continuations(text: &ShellText<'_>, mut index: usize) -> usize {
    while text.starts(index, "\\\n") {
        index += 2;
    }
    index
}

pub(super) fn joined_prefix_end(
    text: &ShellText<'_>,
    mut index: usize,
    prefix: &str,
) -> Option<usize> {
    for (offset, expected) in prefix.chars().enumerate() {
        if offset != 0 {
            index = skip_line_continuations(text, index);
        }
        if text.at(index) != Some(expected) {
            return None;
        }
        index += 1;
    }
    Some(index)
}

static COMMAND_SUBSTITUTION: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(r"\$(?:\\\n)*\((?!(?:\\\n)*\()|`").expect("command substitution pattern")
});
static FD_DUP_SCAN: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(
        r"\A[<>](?:\\\n)*&(?:\\\n)*(?:\d(?:(?:\\\n)*\d)*|-)(?=(?:\\\n)*(?:\z|[\s\x1c-\x1f;&|<>]))",
    )
    .expect("file descriptor scan pattern")
});
static FD_OUTPUT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A\d+>>?\|?\n?\z").expect("file descriptor output pattern"));
static FD_DUP_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A\d*[<>]&(?:\d+|-)\n?\z").expect("file descriptor duplication pattern")
});

pub(super) fn command_substitution(text: &str) -> Result<Option<usize>, ShellParseError> {
    Ok(COMMAND_SUBSTITUTION
        .find(text)?
        .map(|matched| text[..matched.start()].chars().count()))
}

pub(super) fn fd_duplication(
    text: &ShellText<'_>,
    index: usize,
) -> Result<Option<usize>, ShellParseError> {
    let Some(&byte) = text.offsets.get(index) else {
        return Ok(None);
    };
    Ok(FD_DUP_SCAN
        .find(&text.source[byte..])?
        .map(|matched| index + matched.as_str().chars().count()))
}

pub(super) fn fd_output_word(text: &str) -> bool {
    FD_OUTPUT.is_match(text)
}
pub(super) fn fd_duplication_word(text: &str) -> bool {
    FD_DUP_WORD.is_match(text)
}

pub(super) fn scan_unquoted_operator(
    text: &ShellText<'_>,
    index: usize,
) -> Result<Option<(String, usize)>, ShellParseError> {
    if text.at(index) == Some('\n') {
        return Ok(Some(("\n".into(), 1)));
    }
    if !matches!(text.at(index), Some(';' | '&' | '|' | '<' | '>')) {
        return Ok(None);
    }
    if let Some(end) = fd_duplication(text, index)? {
        return Ok(Some((
            text.slice(index, end).replace("\\\n", ""),
            end - index,
        )));
    }
    const OPERATORS: &[&str] = &[
        ">>&|", "&>>|", ">>&", ">&|", "&>|", ">>|", ">|", "<<<", "<<-", "&>>", "&&", "||", "<<",
        ">>", "&>", ";", "|", "&", "<", ">&", ">",
    ];
    Ok(OPERATORS.iter().find_map(|&operator| {
        joined_prefix_end(text, index, operator).map(|end| (operator.to_owned(), end - index))
    }))
}

pub(super) fn compound_comparison_operators(
    text: &ShellText<'_>,
    start: usize,
    end: usize,
) -> HashSet<usize> {
    let mut positions = HashSet::new();
    let mut quote = None;
    let mut depth = 0_i32;
    let mut in_backtick = false;
    let mut position = start;
    while position < end {
        let ch = text.chars[position];
        if ch == '\\' && quote != Some('\'') {
            position += 2;
            continue;
        }
        if let Some(active) = quote {
            if active == ch {
                quote = None;
            }
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if ch == '`' {
            in_backtick = !in_backtick;
        } else if depth != 0 || in_backtick {
            match ch {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
        } else if text.starts(position, "$(") && !text.starts(position, "$((") {
            depth = 1;
            position += 2;
            continue;
        } else if matches!(ch, '<' | '>' | '&' | '|') {
            positions.insert(position);
        }
        position += 1;
    }
    positions
}

pub(super) fn plain_word(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || "_./:=,%-".contains(ch)
}
