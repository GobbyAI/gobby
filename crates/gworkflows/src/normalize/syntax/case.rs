use super::ShellText;
use crate::normalize::{ShellParseError, ansi_c::opens_ansi_c_quote, pyre::py_isspace};
use std::collections::HashMap;

pub(in crate::normalize) const MAX_NESTING: usize = 24;

pub(in crate::normalize) fn pid_parameter_end(text: &ShellText<'_>, index: usize) -> Option<usize> {
    text.starts(index, "$$").then_some(index + 2)
}

pub(in crate::normalize) fn word_expansion_end(
    text: &ShellText<'_>,
    start: usize,
    depth: usize,
) -> Result<Option<usize>, ShellParseError> {
    if depth > MAX_NESTING {
        return Err(ShellParseError::NestingLimit);
    }
    if let Some(end) = pid_parameter_end(text, start) {
        return Ok(Some(end));
    }
    if text.starts(start, "$(") {
        return balanced_parens_end(text, start + 1, depth + 1)?
            .map(Some)
            .ok_or(ShellParseError::UnclosedSubstitution);
    }
    let tick = text.at(start) == Some('`');
    if !tick && !text.starts(start, "${") {
        return Ok(None);
    }
    let closing = if tick { '`' } else { '}' };
    let mut index = start + if tick { 1 } else { 2 };
    let mut quote = None;
    while let Some(ch) = text.at(index) {
        if ch == '\\' && (tick || quote != Some('\'')) {
            index += 2;
            continue;
        }
        if ch == closing && (tick || quote.is_none()) {
            return Ok(Some(index + 1));
        }
        if matches!(quote, Some('\'' | '$')) {
            if ch == '\'' {
                quote = None;
            }
        } else if matches!(ch, '$' | '`')
            && let Some(end) = word_expansion_end(text, index, depth + 1)?
        {
            index = end;
            continue;
        } else if quote.is_none() && opens_ansi_c_quote(text.chars(), index)? {
            quote = Some('$');
            index += 2;
            continue;
        } else if matches!(ch, '\'' | '"') {
            change_quote(&mut quote, ch);
        }
        index += 1;
    }
    Err(ShellParseError::UnclosedWordExpansion)
}

pub(in crate::normalize) fn word_end(
    text: &ShellText<'_>,
    start: usize,
    depth: usize,
    backtick: bool,
) -> Result<usize, ShellParseError> {
    let mut index = start;
    let mut quote = None;
    while let Some(ch) = text.at(index) {
        if ch == '\\' && quote != Some('\'') {
            index += 2;
            continue;
        }
        if backtick && ch == '`' {
            break;
        }
        if matches!(ch, '$' | '`')
            && !matches!(quote, Some('\'' | '$'))
            && let Some(end) = word_expansion_end(text, index, depth)?
        {
            index = end;
            continue;
        }
        if matches!(ch, '\'' | '"') {
            change_quote(&mut quote, ch);
        } else if quote.is_none() && (py_isspace(ch) || "();&|<>".contains(ch)) {
            break;
        }
        index += 1;
    }
    Ok(index.min(text.len()))
}

fn change_quote(quote: &mut Option<char>, ch: char) {
    match *quote {
        None => *quote = Some(ch),
        Some(active) if active == ch => *quote = None,
        _ => {}
    }
}

#[derive(PartialEq, Eq)]
enum Frame {
    Subject,
    In,
    Pattern,
    Body,
}

#[derive(Default)]
struct Level {
    frames: Vec<Frame>,
    pattern_end: Option<usize>,
    past_command_position: bool,
}

#[derive(Default)]
pub(in crate::normalize) struct CaseSyntax {
    levels: HashMap<i32, Level>,
    word_end: usize,
    depth: usize,
    backtick: bool,
}

impl CaseSyntax {
    pub(in crate::normalize) fn new(depth: usize, backtick: bool) -> Self {
        Self {
            depth,
            backtick,
            ..Self::default()
        }
    }

    pub(in crate::normalize) fn pattern_end(&self, level: i32) -> Option<usize> {
        self.levels.get(&level).and_then(|state| state.pattern_end)
    }

    pub(in crate::normalize) fn pattern_paren(
        &mut self,
        text: &ShellText<'_>,
        index: usize,
        level: i32,
        known_end: Option<usize>,
    ) -> Result<bool, ShellParseError> {
        let state = self.levels.entry(level).or_default();
        let ch = text.chars()[index];
        if let Some(end) = state.pattern_end
            && index <= end
        {
            if index == end {
                state.pattern_end = None;
                if let Some(frame) = state.frames.last_mut() {
                    *frame = Frame::Body;
                }
                state.past_command_position = false;
            }
            return Ok(matches!(ch, '(' | ')'));
        }
        if index < self.word_end {
            return Ok(false);
        }
        if state.frames.last() == Some(&Frame::Body)
            && (text.starts(index, ";;") || text.starts(index, ";&"))
        {
            let end = index + if text.starts(index, ";;&") { 3 } else { 2 };
            self.word_end = end;
            return self.start_pattern(text, end, level).map(|()| false);
        }
        if py_isspace(ch) || ";&|(){}".contains(ch) {
            if ";&|\n({}".contains(ch) {
                state.past_command_position = false;
            }
            if ch == ')' {
                self.levels.remove(&level);
            }
            return Ok(false);
        }
        const COMMAND_KEYWORDS: &[&str] = &[
            "if", "then", "else", "elif", "while", "until", "do", "!", "time",
        ];
        if state.frames.is_empty() {
            if state.past_command_position {
                return Ok(false);
            }
            if !["case", "esac"]
                .into_iter()
                .chain(COMMAND_KEYWORDS.iter().copied())
                .any(|word| text.starts(index, word))
            {
                state.past_command_position = true;
                return Ok(false);
            }
        }
        let end = match known_end {
            Some(end) => end,
            None => word_end(text, index, self.depth, self.backtick)?,
        };
        if end == index {
            return Ok(false);
        }
        self.word_end = end;
        let word = text.slice(index, end);
        match state.frames.last_mut() {
            Some(frame @ Frame::Subject) => *frame = Frame::In,
            Some(Frame::In) if word == "in" => {
                self.start_pattern(text, end, level)?;
                self.levels.entry(level).or_default().past_command_position = true;
                return Ok(false);
            }
            Some(Frame::In) => {
                state.frames.pop();
            }
            _ if !state.past_command_position => match word {
                "case" => state.frames.push(Frame::Subject),
                "esac" => {
                    state.frames.pop();
                }
                word if COMMAND_KEYWORDS.contains(&word) => return Ok(false),
                _ => {}
            },
            _ => {}
        }
        state.past_command_position = true;
        Ok(false)
    }

    fn start_pattern(
        &mut self,
        text: &ShellText<'_>,
        mut start: usize,
        level: i32,
    ) -> Result<(), ShellParseError> {
        while text.at(start).is_some_and(py_isspace) {
            start += 1;
        }
        let end = word_end(text, start, self.depth, self.backtick)?;
        let state = self.levels.entry(level).or_default();
        if let Some(frame) = state.frames.last_mut() {
            if text.slice(start, end) == "esac" {
                *frame = Frame::Body;
                state.past_command_position = false;
            } else {
                *frame = Frame::Pattern;
                state.pattern_end =
                    Some(case_pattern_end(text, start, text.len())?.unwrap_or(text.len()));
            }
        }
        Ok(())
    }
}

pub(in crate::normalize) fn balanced_parens_end(
    text: &ShellText<'_>,
    start: usize,
    depth: usize,
) -> Result<Option<usize>, ShellParseError> {
    let mut level = 0;
    let mut quote = None;
    let mut cases = CaseSyntax::new(depth, false);
    let mut position = start;
    while let Some(ch) = text.at(position) {
        if matches!(ch, '$' | '`')
            && !matches!(quote, Some('\'' | '$'))
            && let Some(end) = word_expansion_end(text, position, depth)?
        {
            if quote.is_none() {
                let known_end = word_end(text, end, depth, false)?;
                cases.pattern_paren(text, position, level, Some(known_end))?;
            }
            position = end;
            continue;
        }
        let pattern = quote.is_none() && cases.pattern_paren(text, position, level, None)?;
        if ch == '\\' && quote != Some('\'') {
            position += 2;
            continue;
        }
        if matches!(ch, '\'' | '"') {
            change_quote(&mut quote, ch);
        } else if quote.is_none() && !pattern {
            if ch == '(' {
                level += 1;
            }
            if ch == ')' {
                level -= 1;
                if level == 0 {
                    return Ok(Some(position + 1));
                }
            }
        }
        position += 1;
    }
    Ok(None)
}

pub(in crate::normalize) fn case_pattern_end(
    text: &ShellText<'_>,
    start: usize,
    end: usize,
) -> Result<Option<usize>, ShellParseError> {
    let mut index = start;
    while index < end && text.at(index).is_some_and(py_isspace) {
        index += 1;
    }
    if index < end && text.at(index) == Some('(') {
        index += 1;
    }
    let mut closing = None;
    let mut quote = None;
    let mut contexts = Vec::new();
    while index < end {
        let Some(ch) = text.at(index) else {
            break;
        };
        if ch == '\\' && quote != Some('\'') {
            index += 2;
            continue;
        }
        if let Some(active @ ('\'' | '$' | '`')) = quote {
            if ch == if active == '$' { '\'' } else { active } {
                if active == '`' {
                    (closing, quote) = contexts.pop().unwrap_or_default();
                } else {
                    quote = None;
                }
            }
            index += 1;
            continue;
        }
        if quote.is_none() && opens_ansi_c_quote(text.chars(), index)? {
            quote = Some('$');
            index += 2;
            continue;
        }
        if let Some(end) = pid_parameter_end(text, index) {
            index = end;
            continue;
        }
        if text.starts(index, "$(") || text.starts(index, "${") {
            contexts.push((closing, quote));
            closing = Some(if text.at(index + 1) == Some('(') {
                ')'
            } else {
                '}'
            });
            quote = None;
            index += 2;
            continue;
        }
        if ch == '`' {
            contexts.push((closing, quote));
            closing = Some('`');
            quote = Some('`');
        } else if matches!(ch, '\'' | '"') {
            change_quote(&mut quote, ch);
        } else if quote.is_none() {
            if ch == '(' && closing != Some('}') {
                contexts.push((closing, quote));
                closing = Some(')');
            } else if Some(ch) == closing
                && let Some(parent) = contexts.pop()
            {
                (closing, quote) = parent;
            } else if ch == ')' && contexts.is_empty() {
                return Ok(Some(index));
            }
        }
        index += 1;
    }
    Ok(None)
}
