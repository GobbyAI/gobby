use super::ShellText;
use super::case::{CaseSyntax, pid_parameter_end};
use crate::normalize::ansi_c::opens_ansi_c_quote;
use crate::normalize::pyre::py_isspace;
use crate::normalize::shell::heredoc::skip_heredocs;
use crate::normalize::shell::substitution::{backtick_body, substitution_end};
use crate::normalize::{ShellDialect, ShellParseError, ShellToken, scan_shell_command};
use regex::Regex;
use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

static IDENTIFIER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A[_\p{XID_Start}]\p{XID_Continue}*\z").expect("identifier pattern")
});
static ALNUM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{L}\p{N}_]").expect("alphanumeric pattern"));

pub(in crate::normalize) fn is_identifier(value: &str) -> bool {
    IDENTIFIER.is_match(value)
}

pub(in crate::normalize) fn alnum_or_underscore(value: char) -> bool {
    ALNUM.is_match(value.encode_utf8(&mut [0; 4]))
}

fn separator(word: &str) -> bool {
    matches!(
        word,
        ";" | "\n" | "|" | "|&" | "&" | "&&" | "||" | ";;" | ";&" | ";;&"
    )
}

fn function_header(tokens: &[ShellToken], first: usize) -> Option<(Vec<String>, usize)> {
    if tokens[first].quoted {
        return None;
    }
    let keyword = tokens[first].value == "function";
    let mut names = Vec::new();
    for (index, token) in tokens.iter().enumerate().skip(first + usize::from(keyword)) {
        if token.quoted {
            break;
        }
        let word = token.value.as_str();
        if word == "()" {
            return Some((names, index));
        }
        if word == "{" && keyword {
            return Some((names, first.max(index - 1)));
        }
        let attached = word.strip_suffix("()");
        let name = attached.unwrap_or(word);
        if name.is_empty()
            || name.chars().all(py_isspace)
            || separator(name)
            || matches!(name, "{" | "}" | "(" | ")")
            || name.contains(['$', '\'', '"', '\\', '='])
        {
            break;
        }
        names.push(name.into());
        if attached.is_some() {
            return Some((names, index));
        }
    }
    None
}

#[derive(Default)]
pub(in crate::normalize) struct GroupSpans {
    pub(in crate::normalize) braces: BTreeMap<usize, Option<usize>>,
    pub(in crate::normalize) compounds: BTreeMap<usize, (usize, usize, usize)>,
    pub(in crate::normalize) functions: BTreeMap<usize, (Vec<String>, usize)>,
    pub(in crate::normalize) loop_lists: BTreeMap<usize, usize>,
}

fn closer(word: &str) -> Option<&'static str> {
    match word {
        "if" => Some("fi"),
        "while" | "until" | "for" | "select" => Some("done"),
        "case" => Some("esac"),
        "{" => Some("}"),
        _ => None,
    }
}

pub(in crate::normalize) fn group_spans(
    text: &ShellText<'_>,
) -> Result<GroupSpans, ShellParseError> {
    let scan = scan_shell_command(text.slice(0, text.len()), ShellDialect::Bash)?;
    let mut result = GroupSpans::default();
    let mut fallback_braces = HashSet::new();
    let mut stack = Vec::new();
    let mut position = true;
    let mut skip = None;
    for (index, (token, &(start, end))) in scan.tokens.iter().zip(&scan.spans).enumerate() {
        if skip.is_some_and(|skip| index <= skip) {
            continue;
        }
        let word = token.value.as_str();
        if !token.quoted && separator(word) {
            position = true;
            continue;
        }
        if !position
            && !token.quoted
            && word == "{"
            && (start == 0
                || text
                    .at(start - 1)
                    .is_some_and(|ch| py_isspace(ch) || ";|&(".contains(ch)))
            && text.at(end).is_some_and(py_isspace)
        {
            stack.push((word, start, end));
            fallback_braces.insert(start);
            position = true;
            continue;
        }
        if position && !token.quoted {
            if matches!(word, "for" | "foreach")
                && let Some(tail) = scan.tokens.get(index + 1..index + 3)
                && is_identifier(&tail[0].value)
                && tail[1].value.starts_with('(')
                && !tail[1].quoted
            {
                let (begin, finish) = scan.spans[index + 2];
                result.loop_lists.insert(begin, finish);
            }
            if let Some((names, last)) = function_header(&scan.tokens, index) {
                skip = Some(last);
                result.functions.insert(start, (names, scan.spans[last].1));
                continue;
            }
            if word == "coproc" {
                if let Some(tail) = scan.tokens.get(index + 1..index + 3)
                    && is_identifier(&tail[0].value)
                    && matches!(tail[1].value.as_str(), "{" | "(")
                {
                    skip = Some(index + 1);
                }
                continue;
            }
            if closer(word).is_some() {
                stack.push((word, start, end));
                position = !matches!(word, "for" | "select" | "case");
                continue;
            }
            if stack
                .last()
                .is_some_and(|&(opener, _, _)| closer(opener) == Some(word))
                && let Some((opener, begin, body)) = stack.pop()
            {
                if opener == "{" {
                    result.braces.insert(begin, Some(start));
                } else {
                    result.compounds.insert(begin, (body, start, end));
                }
                position = false;
                continue;
            }
            if matches!(word, "then" | "else" | "elif" | "do" | "!" | "time")
                || word.strip_suffix("()").is_some_and(is_identifier)
            {
                continue;
            }
        }
        position = false;
    }
    for (opener, start, _) in stack {
        if opener == "{" && !fallback_braces.contains(&start) {
            result.braces.insert(start, None);
        }
    }
    Ok(result)
}

pub(in crate::normalize) fn prepare(
    command: &str,
    depth: usize,
    data: bool,
) -> Result<(String, Vec<String>), ShellParseError> {
    let text = ShellText::new(command);
    let groups = if data {
        GroupSpans::default()
    } else {
        group_spans(&text)?
    };
    let mut output = String::new();
    let mut expansions = Vec::new();
    let mut quote = None;
    let mut parameter_quotes = Vec::new();
    let mut cases = CaseSyntax::new(0, false);
    let mut index = 0;
    let mut line_start = 0;
    while let Some(mut ch) = text.at(index) {
        let pattern = !data
            && quote.is_none()
            && parameter_quotes.is_empty()
            && cases.pattern_paren(&text, index, 0, None)?;
        if quote.is_none() {
            if let Some((names, end)) = groups.functions.get(&index) {
                for (offset, name) in names.iter().enumerate() {
                    if offset != 0 {
                        output.push(' ');
                    }
                    output.push_str(name);
                    output.push_str("()");
                }
                index = *end;
                continue;
            }
            if let Some(&end) = groups.loop_lists.get(&index) {
                // Like _prepare in src/gobby/hooks/_provider_shell_syntax.py, loop-list
                // preparation recurses without passing through the substitution limit.
                // Bound this edge so a long list chain returns before exhausting the stack.
                const MAX_LOOP_LIST_DEPTH: usize = 64;
                if depth >= MAX_LOOP_LIST_DEPTH {
                    return Err(ShellParseError::NestingLimit);
                }
                let (_, nested) = prepare(text.slice(index + 1, end - 1), depth + 1, false)?;
                expansions.extend(nested);
                output.push_str("__gobby_loop_list__");
                index = end;
                continue;
            }
            if let Some(&(body, body_end, end)) = groups.compounds.get(&index) {
                output.push_str(&format!("__gobby_group_{}__", expansions.len()));
                let begin = if ["case", "for", "select"]
                    .iter()
                    .any(|word| text.starts(index, word))
                {
                    index
                } else {
                    body
                };
                expansions.push(text.slice(begin, body_end).into());
                index = end;
                continue;
            }
            if !data
                && text.starts(index, "()")
                && index > 0
                && text.at(index - 1).is_some_and(alnum_or_underscore)
            {
                output.push_str("()");
                index += 2;
                continue;
            }
        }
        if ch == '\\' && quote != Some('\'') {
            let end = (index + 2).min(text.len());
            output.push_str(text.slice(index, end));
            index = end;
            continue;
        }
        if !matches!(quote, Some('\'' | '$')) {
            if let Some(end) = pid_parameter_end(&text, index) {
                output.push_str(text.slice(index, end));
                index = end;
                continue;
            }
            if text.starts(index, "${") {
                parameter_quotes.push(quote.take());
                output.push_str("${");
                index += 2;
                continue;
            }
            if quote.is_none()
                && ch == '}'
                && let Some(previous) = parameter_quotes.pop()
            {
                quote = previous;
                output.push(ch);
                index += 1;
                continue;
            }
            if text.starts(index, "$((") || !data && quote.is_none() && text.starts(index, "((") {
                let start = index + if ch == '$' { 2 } else { 1 };
                let end = substitution_end(&text, start, false, depth)?;
                let inner = substitution_end(&text, start + 1, false, depth)?;
                if inner + 1 == end {
                    let (_, nested) = prepare(text.slice(start + 1, inner), depth + 1, true)?;
                    expansions.extend(nested);
                    output.push_str("__gobby_arithmetic__");
                    index = end + 1;
                    continue;
                }
            }
            let process_input = text.starts(index, "<(") || text.starts(index, "=(");
            let process_output = text.starts(index, ">(");
            if text.starts(index, "$(")
                || ch == '`'
                || !data && quote.is_none() && (process_input || process_output)
            {
                let tick = ch == '`';
                let start = index + if tick { 1 } else { 2 };
                let (end, incomplete) = match substitution_end(&text, start, tick, depth) {
                    Ok(end) => (end, false),
                    Err(ShellParseError::UnclosedSubstitution) if data => (text.len(), true),
                    Err(error) => return Err(error),
                };
                if incomplete {
                    output.push_str("__gobby_expansion__");
                } else if process_input {
                    output.push_str(&format!("__gobby_process_input_{}__", expansions.len()));
                } else if process_output {
                    output.push_str(&format!("__gobby_process_output_{}__", expansions.len()));
                } else {
                    output.push_str("__gobby_expansion__");
                }
                let body = text.slice(start, end);
                expansions.push(if tick {
                    backtick_body(body)
                } else {
                    body.into()
                });
                if incomplete {
                    break;
                }
                index = end + 1;
                continue;
            }
        }
        if !data
            && quote.is_none()
            && parameter_quotes.is_empty()
            && (ch == '(' && !pattern || groups.braces.contains_key(&index))
        {
            let end = if ch == '(' {
                substitution_end(&text, index + 1, false, depth)?
            } else {
                groups.braces[&index].ok_or(ShellParseError::UnclosedSubstitution)?
            };
            output.push_str(&format!("__gobby_group_{}__", expansions.len()));
            expansions.push(text.slice(index + 1, end).into());
            index = end + 1;
            continue;
        }
        if !data && quote.is_none() && opens_ansi_c_quote(text.chars(), index)? {
            quote = Some('$');
            output.push_str("$'");
            index += 2;
            continue;
        }
        if !data && matches!(ch, '\'' | '"') {
            if quote.is_none() {
                quote = Some(ch);
            } else if quote == Some(ch) || quote == Some('$') && ch == '\'' {
                quote = None;
            }
        } else if !data && quote.is_none() && parameter_quotes.is_empty() {
            if text.starts(index, ">|") {
                output.push('>');
                index += 2;
                continue;
            }
            if ch == '#'
                && (index == 0
                    || text
                        .at(index - 1)
                        .is_some_and(|prev| " \t\n;|&(".contains(prev)))
            {
                index = text.find(index, text.len(), '\n').unwrap_or(text.len());
                continue;
            }
            if matches!(ch, '(' | ')') {
                ch = ';';
            }
            if ch == '\n' {
                let line = scan_shell_command(&output[line_start..], ShellDialect::Bash)?;
                output.push(ch);
                let body_start = index + 1;
                index = skip_heredocs(&text, &line.tokens, body_start);
                output.push_str(text.slice(body_start, index));
                line_start = output.len();
                continue;
            }
        }
        output.push(ch);
        index += 1;
    }
    if !parameter_quotes.is_empty() {
        return Err(ShellParseError::UnclosedSubstitution);
    }
    Ok((output, expansions))
}
