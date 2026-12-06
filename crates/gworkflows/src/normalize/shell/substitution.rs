use super::heredoc::skip_heredocs;
use super::scan::scan;
use super::{ShellDialect, ShellParseError, ShellToken, is_shell_output_redirection_token};
use crate::normalize::ansi_c::opens_ansi_c_quote;
use crate::normalize::pyre::py_isspace;
use crate::normalize::syntax::case::{
    CaseSyntax, MAX_NESTING, balanced_parens_end, pid_parameter_end,
};
use crate::normalize::syntax::{ShellText, joined_prefix_end, plain_word, skip_line_continuations};

pub(in crate::normalize) fn compound_word_end(
    text: &ShellText<'_>,
    index: usize,
    word_start: bool,
) -> Result<Option<usize>, ShellParseError> {
    let Some(ch @ ('$' | '?' | '*' | '+' | '@' | '!' | '(' | '[')) = text.at(index) else {
        return Ok(None);
    };
    if joined_prefix_end(text, index, "$((").is_some() {
        return balanced_parens_end(text, skip_line_continuations(text, index + 1), 0);
    }
    if "?*+@!".contains(ch) && text.at(index + 1) == Some('(') {
        return balanced_parens_end(text, index + 1, 0);
    }
    if !word_start {
        return Ok(None);
    }
    if text.starts(index, "((") {
        return balanced_parens_end(text, index, 0);
    }
    if ch == '(' {
        return Ok(Some(substitution_end(text, index + 1, false, 0)? + 1));
    }
    if text.starts(index, "[[") && text.at(index + 2).is_some_and(py_isspace) {
        return Ok(double_bracket_end(text, index + 2));
    }
    Ok(None)
}

pub(in crate::normalize) fn double_bracket_end(
    text: &ShellText<'_>,
    start: usize,
) -> Option<usize> {
    let mut quote = None;
    let mut position = start;
    while let Some(ch) = text.at(position) {
        if ch == '\\' && quote != Some('\'') {
            position += 2;
            continue;
        }
        if let Some(active) = quote {
            if ch == active {
                quote = None;
            }
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if text.starts(position, "]]")
            && position
                .checked_sub(1)
                .and_then(|prev| text.at(prev))
                .is_some_and(py_isspace)
            && text
                .at(position + 2)
                .is_none_or(|next| " \t\n;&|)".contains(next))
        {
            return Some(position + 2);
        }
        position += 1;
    }
    None
}

pub(in crate::normalize) fn quoted_substitution_close(
    text: &ShellText<'_>,
    index: usize,
) -> Result<Option<usize>, ShellParseError> {
    let (start, backtick) = match text.at(index) {
        Some('`') => (index + 1, true),
        Some('$') => {
            let Some(start) = joined_prefix_end(text, index, "$(") else {
                return Ok(None);
            };
            if text.at(skip_line_continuations(text, start)) == Some('(') {
                return Ok(None);
            }
            (start, false)
        }
        _ => return Ok(None),
    };
    match substitution_end(text, start, backtick, 0) {
        Ok(close) => Ok(Some(close)),
        // A line scan can encounter a surrogate while finding heredoc openers.
        Err(error @ ShellParseError::UnrepresentableAnsiScalar) => Err(error),
        Err(_) => Ok(None),
    }
}

type Redirect = (ShellToken, (usize, usize));

pub(in crate::normalize) fn substitution_output_redirects(
    text: &ShellText<'_>,
    start: usize,
    end: usize,
) -> Result<Vec<Redirect>, ShellParseError> {
    let Some(source) = (start <= end && end <= text.len()).then(|| text.slice(start, end)) else {
        return Ok(Vec::new());
    };
    let scan = match scan(&ShellText::new(source), ShellDialect::Bash) {
        Ok(scan) => scan,
        // Dropping this error would discard any other redirects in the body.
        Err(error @ ShellParseError::UnrepresentableAnsiScalar) => return Err(error),
        Err(_) => return Ok(Vec::new()),
    };
    let mut redirects = Vec::new();
    for (index, pair) in scan.tokens.windows(2).enumerate() {
        if is_shell_output_redirection_token(&pair[0]) {
            for offset in [index, index + 1] {
                let (lo, hi) = scan.spans[offset];
                redirects.push((scan.tokens[offset].clone(), (start + lo, start + hi)));
            }
        }
    }
    Ok(redirects)
}

pub(in crate::normalize) fn backtick_body(text: &str) -> String {
    let mut body = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(next) = chars.next_if(|next| matches!(next, '$' | '`' | '\\' | '\n'))
        {
            if next != '\n' {
                body.push(next);
            }
        } else {
            body.push(ch);
        }
    }
    body
}

fn plain_substitution_end(text: &ShellText<'_>, start: usize) -> Option<usize> {
    let mut end = start;
    while text
        .at(end)
        .is_some_and(|ch| plain_word(ch) || "+{}(); \t".contains(ch))
    {
        end += 1;
    }
    let prefix = text.slice(start, end);
    if prefix
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
        .any(|word| matches!(word, "case" | "esac"))
    {
        return None;
    }
    let mut balance = 1;
    for (index, ch) in text.chars()[start..end].iter().enumerate() {
        match ch {
            '(' => balance += 1,
            ')' => balance -= 1,
            _ => {}
        }
        if balance == 0 {
            return Some(start + index);
        }
    }
    None
}

pub(in crate::normalize) fn substitution_end(
    text: &ShellText<'_>,
    start: usize,
    backtick: bool,
    depth: usize,
) -> Result<usize, ShellParseError> {
    if depth > MAX_NESTING {
        return Err(ShellParseError::NestingLimit);
    }
    if start > text.len() {
        return Err(ShellParseError::UnclosedSubstitution);
    }
    if !backtick && let Some(end) = plain_substitution_end(text, start) {
        return Ok(end);
    }
    let mut quote = None;
    let mut parameter_quotes = Vec::new();
    let mut level = 1;
    let arithmetic = !backtick && text.at(start) == Some('(');
    let mut cases = CaseSyntax::new(0, backtick);
    let mut line = String::new();
    let mut index = start;
    while let Some(mut ch) = text.at(index) {
        if backtick && ch == '`' {
            return Ok(index);
        }
        let pattern = quote.is_none()
            && !arithmetic
            && parameter_quotes.is_empty()
            && (";&|(){}\n".contains(ch)
                || index == start
                || text
                    .at(index - 1)
                    .is_some_and(|prev| py_isspace(prev) || ";&|(){}".contains(prev)))
            && cases.pattern_paren(text, index, level, None)?;
        if plain_word(ch) {
            let begin = index;
            index += 1;
            while text.at(index).is_some_and(plain_word) {
                index += 1;
            }
            line.push_str(text.slice(begin, index));
            continue;
        }
        if ch == '\\' && (backtick || quote != Some('\'')) {
            let end = (index + 2).min(text.len());
            line.push_str(text.slice(index, end));
            index = end;
            continue;
        }
        if quote.is_none() && opens_ansi_c_quote(text.chars(), index)? {
            quote = Some('$');
            line.push_str("$'");
            index += 2;
            continue;
        }
        if matches!(quote, Some('\'' | '$')) {
            if ch == '\'' {
                quote = None;
            }
        } else if let Some(end) = pid_parameter_end(text, index) {
            line.push_str(text.slice(index, end));
            index = end;
            continue;
        } else if let Some(opening) =
            joined_prefix_end(text, index, "$(").or_else(|| (ch == '`').then_some(index + 1))
        {
            index = substitution_end(text, opening, ch == '`', depth + 1)? + 1;
            line.push_str("__gobby_expansion__");
            continue;
        } else if text.starts(index, "${") {
            parameter_quotes.push(quote.take());
            line.push_str("${");
            index += 2;
            continue;
        } else if quote.is_none()
            && ch == '}'
            && let Some(previous) = parameter_quotes.pop()
        {
            quote = previous;
        } else if matches!(ch, '\'' | '"') {
            if quote.is_none() {
                quote = Some(ch);
            } else if quote == Some(ch) {
                quote = None;
            }
        } else if quote.is_none()
            && parameter_quotes.is_empty()
            && ch == '#'
            && (index == start
                || text
                    .at(index - 1)
                    .is_some_and(|prev| py_isspace(prev) || ";|&(".contains(prev)))
        {
            let mut end = text.find(index, text.len(), '\n').unwrap_or(text.len());
            if backtick {
                end = text.find(index, end, '`').unwrap_or(end);
            }
            line.push_str(text.slice(index, end));
            index = end;
            continue;
        } else if quote.is_none() && !arithmetic && parameter_quotes.is_empty() && ch == '\n' {
            // The line contains expansion markers, so this is a fresh lexical scan.
            let scanned = scan(&ShellText::new(&line), ShellDialect::Bash)?;
            index = skip_heredocs(text, &scanned.tokens, index + 1);
            line.clear();
            continue;
        } else if quote.is_none()
            && !backtick
            && parameter_quotes.is_empty()
            && matches!(ch, '(' | ')')
            && !pattern
        {
            level += if ch == '(' { 1 } else { -1 };
            if level == 0 {
                return Ok(index);
            }
            ch = ';';
        }
        line.push(ch);
        index += 1;
    }
    Err(ShellParseError::UnclosedSubstitution)
}
