//! Compound shell syntax: function bodies, substitutions and case arms
//! (`_normalization_compound.py`). Every position is a code-point index.

use super::ansi_c::opens_ansi_c_quote;
use super::pyre::{py_isspace, py_strip, py_word_char};
use super::shell::substitution::{backtick_body, substitution_end};
use super::syntax::case::case_pattern_end;
use super::syntax::{ShellText, joined_prefix_end, skip_line_continuations};
use super::{ShellDialect, ShellParseError, ShellScan, ShellToken, scan_shell_command};
use regex::Regex;
use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

/// Python's `\s` also matches the information separators `\x1c`-`\x1f`.
static FUNCTION_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"\A(?:(?:function[\s\x1c-\x1f]+)?([^\s\x1c-\x1f;&|()<>"'\\$`]+)[\s\x1c-\x1f]*\([\s\x1c-\x1f]*\)"#,
        r#"|function[\s\x1c-\x1f]+([^\s\x1c-\x1f;&|()<>"'\\$`]+))[\s\x1c-\x1f]*"#,
    ))
    .expect("function header pattern")
});
/// Python's `\b` at byte offset `at`: a Python word character (`isalnum()` or `_`) on
/// exactly one side. The regex crate's Unicode `\b` uses another word definition.
fn py_word_boundary(text: &str, at: usize) -> bool {
    let before = text[..at].chars().next_back().is_some_and(py_word_char);
    let after = text[at..].chars().next().is_some_and(py_word_char);
    before != after
}

/// `_FUNCTION_BODY.match(text)`: `(?:[({]|(?:if|while|until|case|for|select)\b)`.
fn opens_function_body(text: &str) -> bool {
    text.starts_with(['(', '{'])
        || ["if", "while", "until", "case", "for", "select"]
            .into_iter()
            .any(|keyword| text.starts_with(keyword) && py_word_boundary(text, keyword.len()))
}

/// `re.search(r"\b(?:case|esac)\b", text)`, trying every start as Python does.
fn has_case_keyword(text: &str) -> bool {
    text.char_indices().any(|(start, _)| {
        py_word_boundary(text, start)
            && ["case", "esac"].into_iter().any(|keyword| {
                text[start..].starts_with(keyword) && py_word_boundary(text, start + keyword.len())
            })
    })
}

/// A token with its source span and raw source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpannedToken {
    pub(crate) token: ShellToken,
    pub(crate) span: (usize, usize),
    pub(crate) raw: String,
}

fn char_count(text: &str) -> usize {
    text.chars().count()
}

/// Whether a quote ends at the same place read plainly and read as ANSI-C, `quoted` being the text
/// after its opening `'`: an odd run of backslashes before the first `'` escapes it in ANSI-C only.
fn closes_alike(quoted: &[char]) -> bool {
    quoted.iter().position(|&ch| ch == '\'').is_some_and(|end| {
        let run = quoted[..end].iter().rev().take_while(|&&ch| ch == '\\');
        run.count() % 2 == 0
    })
}

/// The command with function headers blanked, and each body's opening position mapped
/// to its function name.
pub(crate) type FunctionBodies = (String, BTreeMap<usize, String>);

/// Blank every function header in place; map each body's opening position to its name.
pub(crate) fn shell_function_bodies(
    command: &str,
    scan: &ShellScan,
) -> Result<Option<FunctionBodies>, ShellParseError> {
    let source = ShellText::new(command);
    let chars = source.chars();
    let length = chars.len();
    let mut view: Vec<char> = Vec::new();
    let mut offsets: Vec<usize> = Vec::new();
    let mut positions: HashMap<usize, usize> = HashMap::new();
    let mut quote: Option<char> = None;
    let mut ansi_c = false;
    let mut escaped = false;
    let mut word_start = true;
    let mut less_than_run = 0usize;
    let mut in_backtick = false;
    // Only line continuations change this view. Otherwise source positions already
    // index the normalized text, including comments and heredocs.
    let joins_lines = command.contains("\\\n");
    let heredoc_ends: HashMap<usize, usize> = if joins_lines && command.contains("<<") {
        scan.heredocs
            .iter()
            .map(|body| (body.start, body.end))
            .collect()
    } else {
        HashMap::new()
    };
    let mut index = if joins_lines { 0 } else { length };
    while index < length {
        let ch = chars[index];
        if quote.is_none() && !escaped && source.starts(index, "\\\n") {
            index += 2;
            continue;
        }
        let mut end = heredoc_ends.get(&index).copied();
        if end.is_none() && quote.is_none() && !escaped && ch == '#' && word_start {
            let mut stop = source.find(index, length, '\n').unwrap_or(length);
            if in_backtick && let Some(close) = source.find(index, stop, '`') {
                stop = close;
            }
            end = Some(stop);
        }
        if let Some(end) = end {
            for (original, &ch) in chars.iter().enumerate().take(end).skip(index) {
                positions.insert(original, view.len());
                offsets.push(original);
                view.push(ch);
            }
            index = end;
            continue;
        }
        let unquoted = quote.is_none() && !escaped;
        word_start = unquoted
            && (py_isspace(ch) || ";&|()<>".contains(ch) || (ch == '-' && less_than_run % 3 == 2));
        less_than_run = if unquoted && ch == '<' {
            less_than_run + 1
        } else {
            0
        };
        if unquoted && ch == '`' {
            in_backtick = !in_backtick;
        }
        positions.insert(index, view.len());
        offsets.push(index);
        view.push(ch);
        if escaped {
            escaped = false;
        } else if ch == '\\' && !(quote == Some('\'') && !ansi_c) {
            escaped = true;
        } else if let Some(open) = quote {
            if ch == open {
                quote = None;
                ansi_c = false;
            }
        } else if matches!(ch, '"' | '\'') {
            ansi_c = ch == '\''
                && match index.checked_sub(1) {
                    // Shells differ on a quote after `$$`. This view needs only its end.
                    Some(prior) => match opens_ansi_c_quote(chars, prior) {
                        Err(_) if closes_alike(&chars[index + 1..]) => false,
                        opens => opens?,
                    },
                    None => false,
                };
            quote = Some(ch);
        }
        index += 1;
    }
    offsets.push(length);
    let joined: String = view.iter().collect();
    let normalized = ShellText::new(if joins_lines { &joined } else { command });
    let mut headers: Vec<(usize, usize)> = Vec::new();
    let mut bodies = BTreeMap::new();
    for &(start, _) in &scan.spans {
        if headers.last().is_some_and(|&(_, end)| start < end) {
            continue;
        }
        let at = if joins_lines {
            match positions.get(&start) {
                Some(&at) => at,
                None => return Err(ShellParseError::UnclosedQuoteOrEscape),
            }
        } else {
            start
        };
        if at > normalized.len() {
            continue;
        }
        let rest = normalized.slice(at, normalized.len());
        let Some(header) = FUNCTION_HEADER.captures(rest) else {
            continue;
        };
        let header_end = at + char_count(&rest[..header.get(0).map_or(0, |m| m.end())]);
        if opens_function_body(normalized.slice(header_end, normalized.len())) {
            let end = if joins_lines {
                offsets[header_end]
            } else {
                header_end
            };
            headers.push((start, end));
            let name = header
                .get(1)
                .or_else(|| header.get(2))
                .map_or("", |name| name.as_str());
            bodies.insert(end, name.to_owned());
        }
    }
    if headers.is_empty() {
        return Ok(None);
    }
    let mut masked: Vec<char> = chars.to_vec();
    for (start, end) in headers {
        let end = end.min(length);
        for slot in &mut masked[start.min(end)..end] {
            *slot = ' ';
        }
    }
    Ok(Some((masked.into_iter().collect(), bodies)))
}

/// Reuse unchanged words after headers are blanked, with conservative fallbacks.
pub(crate) fn scan_function_program(
    command: &str,
    program: &str,
    scan: &ShellScan,
) -> Option<ShellScan> {
    if !scan.heredocs.is_empty() || has_case_keyword(command) {
        return None;
    }
    let source = ShellText::new(command);
    let blanked = ShellText::new(program);
    // Python's `zip(strict=True)` raises on a length mismatch; refuse the same input.
    if scan.tokens.len() != scan.spans.len() {
        return None;
    }
    let mut tokens = Vec::new();
    let mut spans = Vec::new();
    for (token, &(start, end)) in scan.tokens.iter().zip(&scan.spans) {
        let part = blanked.slice(start, end);
        if part == source.slice(start, end) {
            tokens.push(token.clone());
            spans.push((start, end));
        } else if !py_strip(part).is_empty() {
            if token.quoted {
                return None;
            }
            let fragment = scan_shell_command(part, ShellDialect::Bash).ok()?;
            if !fragment.heredocs.is_empty() {
                return None;
            }
            tokens.extend(fragment.tokens);
            spans.extend(
                fragment
                    .spans
                    .iter()
                    .map(|&(left, right)| (start + left, start + right)),
            );
        }
    }
    Some(ShellScan {
        tokens,
        spans,
        heredocs: Vec::new(),
    })
}

/// The body start of a `$(` (not `$((`) or a backtick at `index`.
fn substitution_opening(text: &ShellText<'_>, index: usize, ch: char) -> Option<usize> {
    if ch == '`' {
        return Some(index + 1);
    }
    let opening = joined_prefix_end(text, index, "$(")?;
    joined_prefix_end(text, index, "$((")
        .is_none()
        .then_some(opening)
}

fn substitution_body(text: &ShellText<'_>, start: usize, end: usize, backtick: bool) -> String {
    let body = text.slice(start, end);
    if backtick {
        backtick_body(body)
    } else {
        body.to_owned()
    }
}

/// Expansions in an unquoted heredoc, where quotes are literal. The flag reports an
/// unterminated substitution.
pub(crate) fn heredoc_substitution_bodies(text: &str, depth: usize) -> (Vec<String>, bool) {
    let source = ShellText::new(text);
    let mut bodies = Vec::new();
    let mut index = 0;
    while index < source.len() {
        let ch = source.chars()[index];
        if ch == '\\' {
            index += 2;
            continue;
        }
        if let Some(start) = substitution_opening(&source, index, ch) {
            let backtick = ch == '`';
            let Ok(end) = substitution_end(&source, start, backtick, depth + 1) else {
                return (bodies, true);
            };
            bodies.push(substitution_body(&source, start, end, backtick));
            index = end + 1;
            continue;
        }
        index += 1;
    }
    (bodies, false)
}

/// Separate executed bodies before their operators can split the owning words.
pub(crate) fn command_substitution_bodies(
    text: &str,
    spans: &[(usize, usize)],
    depth: usize,
) -> Result<(String, Vec<(usize, String)>), ShellParseError> {
    let source = ShellText::new(text);
    let chars = source.chars();
    let mut masked: Vec<char> = chars.to_vec();
    let mut bodies = Vec::new();
    let mut covered_until = 0;
    for &(word_start, word_end) in spans {
        // `None`, a plain quote character, or `$` for an ANSI-C quote.
        let mut quote: Option<char> = None;
        let mut index = word_start.max(covered_until);
        while index < word_end.min(chars.len()) {
            let ch = chars[index];
            if ch == '\\' && quote != Some('\'') {
                index += 2;
                continue;
            }
            if quote.is_none() && opens_ansi_c_quote(chars, index)? {
                quote = Some('$');
                index += 2;
                continue;
            }
            if !matches!(quote, Some('\'' | '$'))
                && let Some(start) = substitution_opening(&source, index, ch)
            {
                let backtick = ch == '`';
                let end = substitution_end(&source, start, backtick, depth + 1)?;
                bodies.push((index, substitution_body(&source, start, end, backtick)));
                // Keep an unquoted substitution inside one shell word. Spaces would
                // split assignment prefixes into `x=$(` and `)` tokens.
                let stop = end.min(chars.len());
                for slot in &mut masked[start.min(stop)..stop] {
                    *slot = '_';
                }
                index = end + 1;
                continue;
            }
            if matches!(ch, '"' | '\'') {
                match quote {
                    None => quote = Some(ch),
                    Some(open) if open == ch || (open == '$' && ch == '\'') => quote = None,
                    Some(_) => {}
                }
            }
            index += 1;
        }
        covered_until = covered_until.max(index);
    }
    Ok((masked.into_iter().collect(), bodies))
}

/// Split `<(...)` and `>(...)` bodies from the words that own them.
pub(crate) fn process_substitution_bodies(
    tokens: &[SpannedToken],
    command: &str,
) -> Result<(Vec<SpannedToken>, Vec<String>), ShellParseError> {
    let source = ShellText::new(command);
    let mut owner = Vec::new();
    let mut bodies = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let current = &tokens[index];
        if !current.token.quoted
            && matches!(current.token.value.as_str(), "<" | ">")
            && let Some(following) = tokens.get(index + 1)
        {
            let (start, end) = following.span;
            let raw = source.slice(start, end);
            if skip_line_continuations(&source, current.span.1) == start && raw.starts_with('(') {
                let close = substitution_end(&source, start + 1, false, 0)?;
                bodies.push(source.slice(start + 1, close.min(end)).to_owned());
                index += 2;
                continue;
            }
        }
        owner.push(current.clone());
        index += 1;
    }
    Ok((owner, bodies))
}

/// Process substitutions inside parenthesized patterns that case arms dropped. The flag
/// reports a pattern that does not scan.
pub(crate) fn case_pattern_process_bodies(
    tokens: &[SpannedToken],
    kept: &[SpannedToken],
    command: &str,
) -> Result<(Vec<String>, bool), ShellParseError> {
    let source = ShellText::new(command);
    let mut bodies = Vec::new();
    for spanned in tokens {
        if spanned.token.quoted || kept.iter().any(|kept| kept.span == spanned.span) {
            continue;
        }
        let raw = source.slice(spanned.span.0, spanned.span.1);
        let Some(inner) = raw
            .strip_prefix('(')
            .and_then(|rest| rest.strip_suffix(')'))
        else {
            continue;
        };
        // A failed scan is opaque. So is a token/span length mismatch, where Python's
        // `zip(strict=True)` raises.
        let Ok(scan) = scan_shell_command(inner, ShellDialect::Bash) else {
            return Ok((bodies, true));
        };
        if scan.tokens.len() != scan.spans.len() {
            return Ok((bodies, true));
        }
        let inner_text = ShellText::new(inner);
        let inner_tokens: Vec<SpannedToken> = scan
            .tokens
            .into_iter()
            .zip(scan.spans)
            .map(|(token, span)| SpannedToken {
                token,
                span,
                raw: inner_text.slice(span.0, span.1).to_owned(),
            })
            .collect();
        bodies.extend(process_substitution_bodies(&inner_tokens, inner)?.1);
    }
    Ok((bodies, false))
}

fn starts_in_paren(source: &ShellText<'_>, spanned: &SpannedToken) -> bool {
    source
        .slice(spanned.span.0, spanned.span.1)
        .starts_with("in(")
}

/// Remove case header and pattern syntax, keeping each arm's executable tokens.
/// Returns the kept tokens, the case depth and whether a new arm is still pending.
pub(crate) fn case_arm_tokens(
    tokens: &[SpannedToken],
    mut case_depth: usize,
    mut new_arm: bool,
    command: &str,
) -> Result<(Vec<SpannedToken>, usize, bool), ShellParseError> {
    let source = ShellText::new(command);
    let mut parts: Vec<SpannedToken> = tokens.to_vec();
    let mut pattern_start = None;
    let keyword = |parts: &[SpannedToken], word: &str| {
        parts
            .first()
            .is_some_and(|first| !first.token.quoted && first.token.value == word)
    };
    if keyword(&parts, "esac") {
        return Ok((parts[1..].to_vec(), case_depth.saturating_sub(1), false));
    }
    if keyword(&parts, "case") {
        case_depth += 1;
        // The case word may itself be quoted; only the unquoted keyword opens arms.
        let found = parts
            .iter()
            .enumerate()
            .skip(2)
            .find(|(_, spanned)| {
                (!spanned.token.quoted && spanned.token.value == "in")
                    || starts_in_paren(&source, spanned)
            })
            .map(|(index, _)| index);
        match found {
            Some(at) if starts_in_paren(&source, &parts[at]) => {
                pattern_start = Some(parts[at].span.0 + 2);
                parts = parts[at..].to_vec();
            }
            Some(at) => parts = parts[at + 1..].to_vec(),
            None => parts.clear(),
        }
        new_arm = true;
    }
    if case_depth == 0 || !new_arm {
        return Ok((parts, case_depth, false));
    }
    if parts.is_empty() {
        return Ok((Vec::new(), case_depth, true));
    }
    let start = pattern_start.unwrap_or_else(|| {
        parts
            .iter()
            .map(|spanned| spanned.span.0)
            .min()
            .unwrap_or_default()
    });
    let end = parts
        .iter()
        .map(|spanned| spanned.span.1)
        .max()
        .unwrap_or_default();
    let Some(terminator) = case_pattern_end(&source, start, end)? else {
        return Ok((Vec::new(), case_depth, true));
    };
    let mut kept = Vec::new();
    for spanned in &parts {
        let (word_start, word_end) = spanned.span;
        if word_start > terminator {
            kept.push(spanned.clone());
        } else if word_end > terminator + 1 {
            // Only the word crossing the boundary is retokenized; the other words keep
            // their identity and quote provenance.
            let tail_start = terminator + 1;
            let tail = scan_shell_command(source.slice(tail_start, word_end), ShellDialect::Bash)?;
            // Python's `zip(strict=True)` raises on a length mismatch: leave it unresolved.
            if tail.tokens.len() != tail.spans.len() {
                return Ok((Vec::new(), case_depth, true));
            }
            for (token, (left, right)) in tail.tokens.into_iter().zip(tail.spans) {
                let span = (tail_start + left, tail_start + right);
                kept.push(SpannedToken {
                    token,
                    span,
                    raw: source.slice(span.0, span.1).to_owned(),
                });
            }
        }
    }
    Ok((kept, case_depth, false))
}
