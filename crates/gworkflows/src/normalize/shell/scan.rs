use super::heredoc::{PendingHeredoc, take_bodies};
use super::substitution::{
    compound_word_end, quoted_substitution_close, substitution_end, substitution_output_redirects,
};
use super::{
    ShellDialect, ShellParseError, ShellScan, ShellToken, is_shell_output_redirection_token,
};
use crate::normalize::ansi_c::{decode_ansi_c_escape, opens_ansi_c_quote};
use crate::normalize::pyre::py_isspace;
use crate::normalize::syntax::case::{CaseSyntax, MAX_NESTING};
use crate::normalize::syntax::{
    ShellText, command_substitution, compound_comparison_operators, joined_prefix_end, plain_word,
    scan_unquoted_operator, skip_line_continuations,
};
use regex::Regex;
use std::collections::HashSet;
use std::mem;
use std::sync::LazyLock;

static PLAIN_COMMAND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[A-Za-z0-9_./:=,+%{}(); \t-]*\z").expect("plain command pattern")
});
static PLAIN_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[A-Za-z0-9_./:=,+%{}-]+(?:\(\)[A-Za-z0-9_./:=,+%{}-]*)*|;")
        .expect("plain token pattern")
});

type Redirect = (ShellToken, (usize, usize));

#[derive(Default)]
struct Scanner {
    scan: ShellScan,
    current: String,
    quoted: bool,
    start: Option<usize>,
    pending: Vec<PendingHeredoc>,
    heredoc_operator: Option<bool>,
    redirects: Vec<Redirect>,
}

impl Scanner {
    fn begin(&mut self, index: usize) {
        self.start.get_or_insert(index);
    }

    fn flush(&mut self, end: usize) {
        if !self.current.is_empty() || self.quoted {
            if let Some(strip_tabs) = self.heredoc_operator.take() {
                self.pending.push(PendingHeredoc {
                    delimiter: self.current.clone(),
                    strip_tabs,
                    quoted: self.quoted,
                    opener: self.scan.tokens.len(),
                });
            }
            self.scan.tokens.push(ShellToken {
                value: mem::take(&mut self.current),
                quoted: self.quoted,
            });
            self.scan.spans.push((self.start.unwrap_or(end), end));
            for (token, span) in self.redirects.drain(..) {
                self.scan.tokens.push(token);
                self.scan.spans.push(span);
            }
            self.quoted = false;
        }
        self.start = None;
    }

    fn operator(
        &mut self,
        text: &ShellText<'_>,
        index: usize,
        mut operator: String,
        mut length: usize,
    ) -> usize {
        let mut start = index;
        let first = operator.as_bytes()[0];
        let value = if matches!(first, b'<' | b'>')
            && joined_prefix_end(text, index, if first == b'<' { "<(" } else { ">(" }).is_none()
            && !self.current.is_empty()
            && !self.quoted
            && self.heredoc_operator.is_none()
            && self.current.bytes().all(|byte| byte.is_ascii_digit())
        {
            start = self.start.take().unwrap_or(index);
            if operator == ">&" {
                operator.truncate(1);
                length = 1;
            }
            let mut value = mem::take(&mut self.current);
            value.push_str(&operator);
            value
        } else {
            self.flush(index);
            operator.clone()
        };
        let end = index + length;
        self.scan.tokens.push(ShellToken {
            value,
            quoted: false,
        });
        self.scan.spans.push((start, end));
        if operator == "\n" && !self.pending.is_empty() {
            return take_bodies(
                text,
                end,
                mem::take(&mut self.pending),
                &mut self.scan.heredocs,
            );
        }
        if matches!(operator.as_str(), "<<" | "<<-") {
            self.heredoc_operator = Some(operator == "<<-");
        }
        end
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Quote {
    Single,
    Ansi,
    Double,
}

fn plain_scan(command: &str) -> Option<ShellScan> {
    if !PLAIN_COMMAND.is_match(command) {
        return None;
    }
    let mut scan = ShellScan::default();
    let mut end = 0;
    for word in PLAIN_TOKEN.find_iter(command) {
        if !command.as_bytes()[end..word.start()]
            .iter()
            .all(|byte| matches!(byte, b' ' | b'\t'))
            || matches!(word.as_str(), "case" | "esac")
        {
            return None;
        }
        scan.tokens.push(ShellToken {
            value: word.as_str().into(),
            quoted: false,
        });
        scan.spans.push((word.start(), word.end()));
        end = word.end();
    }
    command.as_bytes()[end..]
        .iter()
        .all(|byte| matches!(byte, b' ' | b'\t'))
        .then_some(scan)
}

pub(super) fn scan(
    text: &ShellText<'_>,
    dialect: ShellDialect,
    depth: usize,
) -> Result<ShellScan, ShellParseError> {
    if depth > MAX_NESTING {
        return Err(ShellParseError::NestingLimit);
    }
    if let Some(scan) = plain_scan(text.slice(0, text.len())) {
        return Ok(scan);
    }
    let mut state = Scanner::default();
    let mut index = 0;
    let mut quote = None;
    let mut escaped = false;
    let mut comparisons = HashSet::new();
    let mut cases = CaseSyntax::new(depth, false);
    let mut arm_terminator = None;
    while let Some(ch) = text.at(index) {
        if matches!(quote, Some(Quote::Single | Quote::Ansi)) {
            if quote == Some(Quote::Ansi) && ch == '\\' && index + 1 < text.len() {
                let (decoded, end) = decode_ansi_c_escape(text.chars(), index, dialect)?;
                state.current.push_str(&decoded);
                index = end;
                continue;
            }
            if ch == '\'' {
                quote = None;
            } else {
                state.current.push(ch);
            }
            index += 1;
            continue;
        }
        if escaped {
            state.current.push(ch);
            escaped = false;
            index += 1;
            continue;
        }
        if quote == Some(Quote::Double) {
            if ch == '\\' {
                if text.starts(index, "\\\n") {
                    index += 2;
                    continue;
                }
                state.quoted = true;
                escaped = true;
            } else if ch == '"' {
                quote = None;
            } else if let Some(close) = quoted_substitution_close(text, index, depth) {
                let start = if ch == '`' {
                    index + 1
                } else {
                    skip_line_continuations(text, index + 1) + 1
                };
                state.redirects.extend(substitution_output_redirects(
                    text,
                    start,
                    close,
                    depth + 1,
                ));
                state.current.push_str(text.slice(index, close + 1));
                index = close + 1;
                continue;
            } else {
                state.current.push(ch);
            }
            index += 1;
            continue;
        }
        if matches!(ch, ' ' | '\t') {
            state.flush(index);
            index += 1;
            while matches!(text.at(index), Some(' ' | '\t')) {
                index += 1;
            }
            continue;
        }
        let pattern_end = cases.pattern_end(0);
        if (state.start.is_none() || "();&|\n".contains(ch) || pattern_end == Some(index))
            && cases.pattern_paren(text, index, 0, None)?
            && ch == ')'
            && pattern_end == Some(index)
        {
            arm_terminator = Some(index);
        }
        if ch == '(' && arm_terminator.is_some_and(|end| end + 1 == index) {
            state.flush(index);
        }
        if ch == '#' && state.start.is_none() {
            index = text.find(index, text.len(), '\n').unwrap_or(text.len());
            continue;
        }
        if plain_word(ch) {
            state.begin(index);
            let start = index;
            index += 1;
            while text.at(index).is_some_and(plain_word) {
                index += 1;
            }
            state.current.push_str(text.slice(start, index));
            continue;
        }
        if ch == '`' {
            state.begin(index);
            let end = substitution_end(text, index + 1, true, depth)? + 1;
            state.current.push_str(text.slice(index, end));
            index = end;
            continue;
        }
        if ch == '\\' {
            if text.starts(index, "\\\n") {
                if arm_terminator.is_some_and(|end| end + 1 == index) {
                    arm_terminator = Some(index + 1);
                }
                index += 2;
                continue;
            }
            state.begin(index);
            state.quoted = true;
            escaped = true;
            index += 1;
            continue;
        }
        if ch == '\'' || opens_ansi_c_quote(text.chars(), index)? {
            state.begin(index);
            state.quoted = true;
            let ansi = ch == '$';
            quote = Some(if ansi { Quote::Ansi } else { Quote::Single });
            index += if ansi { 2 } else { 1 };
            continue;
        }
        if ch == '"' {
            state.begin(index);
            state.quoted = true;
            quote = Some(Quote::Double);
            index += 1;
            continue;
        }
        if comparisons.contains(&index) {
            state.begin(index);
            state.quoted = true;
            state.current.push(ch);
            index += 1;
            continue;
        }
        if let Some(end) = compound_word_end(
            text,
            index,
            state.current.is_empty() && !state.quoted,
            depth,
        )? {
            if cases.pattern_end(0) == Some(end - 1) {
                cases.pattern_paren(text, end - 1, 0, None)?;
                arm_terminator = Some(end - 1);
            }
            let subshell = ch == '(' && !text.starts(index, "((");
            if !subshell && command_substitution(text.slice(index + 1, end))?.is_some() {
                comparisons.extend(compound_comparison_operators(text, index, end));
            } else {
                state.begin(index);
                state.current.push_str(text.slice(index, end));
                index = end;
                continue;
            }
        }
        if ch == ')'
            && !state.current.is_empty()
            && state
                .scan
                .tokens
                .last()
                .is_some_and(is_shell_output_redirection_token)
        {
            state.flush(index);
        }
        if let Some((operator, length)) = scan_unquoted_operator(text, index)? {
            index = state.operator(text, index, operator, length);
            continue;
        }
        if py_isspace(ch) {
            state.flush(index);
        } else {
            state.begin(index);
            state.current.push(ch);
        }
        index += 1;
    }
    if quote.is_some() || escaped {
        return Err(ShellParseError::UnclosedQuoteOrEscape);
    }
    state.flush(text.len());
    Ok(state.scan)
}
