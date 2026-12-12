//! Assignment expansions recognized where shell quoting permits expansion
//! (`_parameter_sets` and `_literal_arithmetic` in `command_environment.py`).

use std::sync::LazyLock;

use regex::Regex;

use super::Check;
use crate::normalize::shell::substitution::{backtick_body, substitution_end};
use crate::normalize::syntax::{ShellText, joined_prefix_end, skip_line_continuations};

pub(crate) static INDEXED_PARAMETER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A#?[A-Za-z_][A-Za-z0-9_]*\[").expect("index pattern"));
pub(crate) static SUBSTRING_PARAMETER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A(?:[A-Za-z_][A-Za-z0-9_]*|[0-9]+|[@*?#$!-]):").expect("substring pattern")
});
// Python's `\s` also matches the information separators `\x1c`-`\x1f`; `\d` is Unicode in
// both engines.
pub(crate) static LITERAL_ARITHMETIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[0-9\s\x1c-\x1f.()+*/%<>&|^~!?:=,+-]+\z").expect("arithmetic pattern")
});

/// Prove arithmetic cannot follow a variable into another expression.
pub(in crate::normalize) fn literal_arithmetic(value: &str) -> bool {
    LITERAL_ARITHMETIC.is_match(value)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Quoting {
    Word,
    Heredoc,
}

impl Check<'_> {
    /// `${variable=`, `${variable:=` and their line-continued spellings, at `index`.
    fn assigns_at(&self, text: &ShellText<'_>, index: usize) -> bool {
        let Some(mut end) = joined_prefix_end(text, index, &format!("${{{}", self.variable)) else {
            return false;
        };
        end = skip_line_continuations(text, end);
        if text.at(end) == Some(':') {
            end = skip_line_continuations(text, end + 1);
        }
        text.at(end) == Some('=')
    }

    /// Whether `raw_word` (up to `word_end` code points) expands an assignment to the
    /// variable, or, with `literal_reference`, an expression that may evaluate it.
    /// Command substitution bodies are collected into `substitutions` when given.
    pub(super) fn parameter_sets(
        &self,
        raw_word: &str,
        quoting: Quoting,
        word_end: Option<usize>,
        literal_reference: bool,
        mut substitutions: Option<&mut Vec<String>>,
    ) -> bool {
        let text = ShellText::new(raw_word);
        let chars = text.chars();
        let mut quote: Option<char> = None;
        let mut escaped = false;
        let mut skip_until = 0;
        for (index, &ch) in chars.iter().enumerate() {
            if word_end.is_some_and(|end| index >= end) {
                break;
            }
            if index < skip_until {
                continue;
            }
            if escaped {
                escaped = false;
            } else if ch == '\\' && quote != Some('\'') {
                escaped = true;
            } else if quoting == Quoting::Word && quote == Some(ch) {
                quote = None;
            } else if quoting == Quoting::Word && matches!(ch, '\'' | '"') && quote.is_none() {
                quote = Some(ch);
            } else if quote != Some('\'')
                && (ch == '`'
                    || joined_prefix_end(&text, index, "$(").is_some()
                    || (quote.is_none()
                        && matches!(ch, '<' | '>')
                        && joined_prefix_end(&text, index, &format!("{ch}(")).is_some()))
            {
                let tick = ch == '`';
                let opening = if tick {
                    index + 1
                } else {
                    joined_prefix_end(&text, index, &format!("{ch}(")).unwrap_or(index + 1)
                };
                let Ok(end) = substitution_end(&text, opening, tick, 0) else {
                    return literal_reference;
                };
                let body = text.slice(opening, end);
                if joined_prefix_end(&text, index, "$((").is_some() {
                    if literal_reference && !literal_arithmetic(body) {
                        return true;
                    }
                } else if let Some(substitutions) = substitutions.as_deref_mut() {
                    substitutions.push(if tick {
                        backtick_body(body)
                    } else {
                        body.to_owned()
                    });
                }
                skip_until = end + 1;
            } else if ch == '$' && quote != Some('\'') {
                if self.assigns_at(&text, index) {
                    return true;
                }
                if !literal_reference {
                    continue;
                }
                if joined_prefix_end(&text, index, "$[").is_some() {
                    return true;
                }
                let Some(opening) = joined_prefix_end(&text, index, "${") else {
                    continue;
                };
                let end = text.find(opening, chars.len(), '}').unwrap_or(chars.len());
                let body = text.slice(opening, end);
                // Indexed parameters and substring offsets can evaluate variables as
                // arithmetic even when the containing command only prints data.
                if body.starts_with('!') || INDEXED_PARAMETER.is_match(body) {
                    return true;
                }
                let Some(offset) = SUBSTRING_PARAMETER.find(body) else {
                    continue;
                };
                let offset = &body[offset.end()..];
                if !offset.starts_with(['-', '+', '=', '?']) && !literal_arithmetic(offset) {
                    return true;
                }
            }
        }
        false
    }
}
