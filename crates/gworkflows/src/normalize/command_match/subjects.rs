//! The executable subjects of a command: one per executable segment, with command
//! substitutions, groups and executed heredoc bodies resolved through the same rules
//! (`executable_command_subjects` and `_subjects` in `command_matching.py`). Every position is
//! a code point, as Python's string indexes are.

use std::sync::LazyLock;

use regex::Regex;

use super::heredoc::{
    HeredocExecution, HeredocSource, classify_heredoc_execution, heredoc_free_text,
};
use super::uv::language_stage;
use crate::normalize::ansi_c::opens_ansi_c_quote;
use crate::normalize::commands::shell_command_name;
use crate::normalize::compound::{
    SpannedToken, case_arm_tokens, heredoc_substitution_bodies, scan_function_program,
    shell_function_bodies,
};
use crate::normalize::execution::SHELLS;
use crate::normalize::shell::heredoc::skip_heredocs;
use crate::normalize::shell::substitution::{backtick_body, substitution_end};
use crate::normalize::shell::{
    ShellDialect, ShellParseError, ShellToken, is_fd_duplication_token,
    is_shell_input_redirection_token, is_shell_output_redirection_token,
};
use crate::normalize::syntax::{ShellText, joined_prefix_end};

use super::scan_shell_command;
use crate::normalize::words::{UnwrapOptions, unwrap};

type Fallible<T> = Result<T, ShellParseError>;

pub(crate) static SUBSTITUTION_OPENING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$(?:\\\n)*\(|`|[<>](?:\\\n)*\(").expect("substitution opening pattern")
});
/// `re.sub(r"([$`\\])", r"\\\1", text)`.
pub(crate) static PROJECTION_ESCAPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([$`\\])").expect("projection escape pattern"));
const SEQUENCING_TOKENS: [&str; 5] = ["&&", "||", ";", "&", "\n"];
/// A newline right after one of these continues the same command list.
const CONTINUATION_OPERATORS: [&str; 3] = ["|", "&&", "||"];
const CONTROL_PREFIXES: [&str; 13] = [
    "if", "then", "else", "elif", "fi", "while", "until", "do", "done", "!", "time", "{", "}",
];

/// Whether a heredoc body that Python or Node parses is a subject or stays data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanguageBodies {
    Subjects,
    Data,
}

/// A token, or a token with its span, as the stage helpers read it.
pub(crate) trait AsToken {
    fn token(&self) -> &ShellToken;
}

impl AsToken for ShellToken {
    fn token(&self) -> &ShellToken {
        self
    }
}

impl AsToken for SpannedToken {
    fn token(&self) -> &ShellToken {
        &self.token
    }
}

fn is_unquoted(token: &ShellToken, value: &str) -> bool {
    !token.quoted && token.value == value
}

/// The indices of each pipeline stage's tokens, without unquoted newlines.
pub(crate) fn pipeline_stages<T: AsToken>(tokens: &[T]) -> Vec<Vec<usize>> {
    let mut stages = vec![Vec::new()];
    for (index, token) in tokens.iter().enumerate() {
        let token = token.token();
        if is_unquoted(token, "|") {
            stages.push(Vec::new());
        } else if !is_unquoted(token, "\n") {
            stages.last_mut().expect("a stage").push(index);
        }
    }
    stages
}

/// Shell control prefixes removed to expose a stage's command position.
pub(crate) fn command_tokens<'a, T: AsToken>(tokens: &[T], mut stage: &'a [usize]) -> &'a [usize] {
    while let Some(&first) = stage.first() {
        let token = tokens[first].token();
        if token.quoted || !CONTROL_PREFIXES.contains(&token.value.as_str()) {
            break;
        }
        stage = &stage[1..];
        if token.value == "time" {
            for option in ["-p", "--"] {
                if stage
                    .first()
                    .is_some_and(|&next| is_unquoted(tokens[next].token(), option))
                {
                    stage = &stage[1..];
                }
            }
        }
    }
    stage
}

/// A pipeline stage's words without its redirections.
pub(super) fn stage_words<'a>(tokens: impl IntoIterator<Item = &'a ShellToken>) -> Vec<String> {
    let mut words = Vec::new();
    let mut skip_operand = false;
    for token in tokens {
        if skip_operand {
            skip_operand = false;
            continue;
        }
        if is_fd_duplication_token(token) {
            continue;
        }
        if is_shell_input_redirection_token(token) || is_shell_output_redirection_token(token) {
            skip_operand = true;
            continue;
        }
        words.push(token.value.clone());
    }
    words
}

/// Each stage's words, for a run of plain tokens.
pub(super) fn stages_words(tokens: &[ShellToken]) -> Vec<Vec<String>> {
    pipeline_stages(tokens)
        .iter()
        .map(|stage| stage_words(stage.iter().map(|&index| &tokens[index])))
        .collect()
}

/// Whether a segment runs what its substitutions print (`sh -c "$(…)"`).
fn runs_substitution_output(tokens: &[ShellToken]) -> bool {
    stages_words(tokens).iter().any(|words| {
        unwrap(words, UnwrapOptions::default())
            .words
            .first()
            .is_some_and(|word| SHELLS.contains(&shell_command_name(word)))
    })
}

/// `(first, last)` token indices of each segment between unquoted sequencing tokens.
pub(crate) fn split_segments(tokens: &[ShellToken]) -> Vec<(usize, usize)> {
    let mut segments = Vec::new();
    let mut first = None;
    for (index, token) in tokens.iter().enumerate() {
        if token.quoted || !SEQUENCING_TOKENS.contains(&token.value.as_str()) {
            first.get_or_insert(index);
            continue;
        }
        if token.value == "\n"
            && index > 0
            && !tokens[index - 1].quoted
            && CONTINUATION_OPERATORS.contains(&tokens[index - 1].value.as_str())
        {
            continue;
        }
        if let Some(start) = first.take() {
            segments.push((start, index - 1));
        }
    }
    if let Some(start) = first {
        segments.push((start, tokens.len() - 1));
    }
    segments
}

/// The command substitutions an unquoted heredoc body runs; a body whose substitutions
/// cannot be delimited is matched whole.
fn substitution_spans(body: &str) -> Vec<String> {
    let (bodies, unclosed) = heredoc_substitution_bodies(body, 0);
    if unclosed {
        vec![body.to_owned()]
    } else {
        bodies
    }
}

fn slice(chars: &[char], start: usize, end: usize) -> String {
    let end = end.min(chars.len());
    chars[start.min(end)..end].iter().collect()
}

/// The match subjects of `command`: one per executable segment. A command the scanner
/// cannot parse, or that has no tokens, is matched whole, the fail-closed reading.
pub fn executable_command_subjects(command: &str, language_bodies: LanguageBodies) -> Vec<String> {
    try_executable_command_subjects(command, language_bodies)
        .unwrap_or_else(|_| vec![command.to_owned()])
}

/// [`executable_command_subjects`] without its fallback for a command that cannot be read.
pub(super) fn try_executable_command_subjects(
    command: &str,
    language_bodies: LanguageBodies,
) -> Fallible<Vec<String>> {
    subjects(command, 0, None, None, language_bodies)
}

fn subjects(
    command: &str,
    depth: usize,
    heredoc_source: Option<HeredocSource>,
    correlated: Option<&mut Vec<String>>,
    language_bodies: LanguageBodies,
) -> Fallible<Vec<String>> {
    match correlated {
        Some(correlations) => segment_subjects(
            command,
            depth,
            heredoc_source,
            correlations,
            language_bodies,
        ),
        None => {
            let mut correlations = Vec::new();
            let mut found = segment_subjects(
                command,
                depth,
                heredoc_source,
                &mut correlations,
                language_bodies,
            )?;
            found.extend(correlations);
            Ok(found)
        }
    }
}

fn segment_subjects(
    command: &str,
    depth: usize,
    heredoc_source: Option<HeredocSource>,
    correlations: &mut Vec<String>,
    language_bodies: LanguageBodies,
) -> Fallible<Vec<String>> {
    let whole = || Ok(vec![command.to_owned()]);
    let Ok(mut scan) = scan_shell_command(command, ShellDialect::Bash) else {
        return whole();
    };
    // Language source has its own syntax; a variable named cat is not a data sink.
    if heredoc_source == Some(HeredocSource::Language) {
        return whole();
    }
    let mut command = command.to_owned();
    match shell_function_bodies(&command, &scan) {
        Ok(Some((program, _))) => {
            scan = match scan_function_program(&command, &program, &scan) {
                Some(scan) => scan,
                None => match scan_shell_command(&program, ShellDialect::Bash) {
                    Ok(scan) => scan,
                    Err(_) => return whole(),
                },
            };
            command = program;
        }
        Ok(None) => {}
        Err(_) => return whole(),
    }
    if heredoc_source == Some(HeredocSource::Shell) && scan.heredocs.is_empty() {
        return Ok(vec![command]);
    }
    let text = ShellText::new(&command);
    let chars = text.chars();
    if splits_substitution(&text, &scan.spans, depth) && !runs_substitution_output(&scan.tokens) {
        let resolved = resolve_substitutions(&command, depth, correlations, language_bodies)?;
        if resolved[0] != command {
            let mut projected = subjects(
                &resolved[0],
                depth,
                None,
                Some(correlations),
                language_bodies,
            )?;
            projected.extend(resolved.into_iter().skip(1));
            return Ok(projected);
        }
    }
    let segments = split_segments(&scan.tokens);
    if segments.is_empty() {
        return Ok(vec![command]);
    }
    // A quoted substitution's redirects follow its word with spans inside it, so a
    // segment's text runs from its earliest start to its latest end.
    let mut raw = Vec::with_capacity(segments.len());
    let mut arms = Vec::with_capacity(segments.len());
    let mut case_depth = 0;
    let mut pending = false;
    let mut previous_end = 0;
    let mut heredoc_index = 0;
    for &(first, last) in &segments {
        let spanned: Vec<SpannedToken> = (first..=last)
            .map(|index| SpannedToken {
                token: scan.tokens[index].clone(),
                span: scan.spans[index],
                raw: text
                    .slice(scan.spans[index].0, scan.spans[index].1)
                    .to_owned(),
            })
            .collect();
        let start = scan.spans[first].0;
        let gap = text.slice(previous_end, start);
        previous_end = scan.spans[last].1;
        let new_arm = pending || gap.contains(";;") || gap.contains(";&");
        let mut kept;
        (kept, case_depth, pending) = case_arm_tokens(&spanned, case_depth, new_arm, &command)?;
        while !kept.is_empty() {
            let case_start = pipeline_stages(&kept).iter().find_map(|stage| {
                let head = command_tokens(&kept, stage);
                head.first().copied().filter(|&index| {
                    let token = &kept[index].token;
                    !token.quoted && matches!(token.value.as_str(), "case" | "esac")
                })
            });
            let Some(case_start) = case_start else {
                break;
            };
            (kept, case_depth, pending) =
                case_arm_tokens(&kept[case_start..], case_depth, false, &command)?;
        }
        let segment_spans = &scan.spans[first..=last];
        let cursor = segment_spans.iter().map(|span| span.0).min().unwrap_or(0);
        let end = segment_spans.iter().map(|span| span.1).max().unwrap_or(0);
        while heredoc_index < scan.heredocs.len() && scan.heredocs[heredoc_index].start < cursor {
            heredoc_index += 1;
        }
        let low = heredoc_index;
        while heredoc_index < scan.heredocs.len() && scan.heredocs[heredoc_index].start < end {
            heredoc_index += 1;
        }
        let bodies = &scan.heredocs[low..heredoc_index];
        raw.push(heredoc_free_text(chars, cursor, end, bodies));
        arms.push(match kept.first() {
            Some(head) if *head != spanned[0] => {
                Some(heredoc_free_text(chars, head.span.0, end, bodies))
            }
            _ => None,
        });
    }
    let mut found = Vec::new();
    for ((text, arm), &(first, last)) in raw.iter().zip(&arms).zip(&segments) {
        let segment_tokens = &scan.tokens[first..=last];
        for candidate in std::iter::once(text).chain(arm) {
            found.extend(group_subjects(
                candidate,
                depth,
                correlations,
                language_bodies,
                runs_substitution_output(segment_tokens),
            )?);
        }
    }
    let mut owner = 0;
    let mut classifications: Vec<Option<HeredocExecution>> =
        (0..segments.len()).map(|_| None).collect();
    for heredoc in &scan.heredocs {
        while owner < segments.len() && segments[owner].1 < heredoc.opener {
            owner += 1;
        }
        if owner == segments.len() || segments[owner].0 > heredoc.opener {
            // Python raises StopIteration for a heredoc no segment owns, which no caller
            // catches as a parse failure. The whole command stays one subject instead.
            return Err(ShellParseError::UnclosedSubstitution);
        }
        let (first, last) = segments[owner];
        let classification = classifications[owner].get_or_insert_with(|| {
            let tokens = &scan.tokens[first..=last];
            let stages = stages_words(tokens);
            let languages = stages.iter().map(|words| language_stage(words)).collect();
            classify_heredoc_execution(tokens, &raw[owner], &stages, languages)
        });
        let opener = heredoc.opener - first;
        let as_data = language_bodies == LanguageBodies::Data
            && classification.runs_language(heredoc, opener);
        let emit_body = classification.may_execute(heredoc, opener) && !as_data;
        let source = classification.source;
        if emit_body {
            // Each executed body has its own quote context. Joining it to the owner or a
            // sibling lets an interpreter quote hide later commands.
            found.extend(subjects(
                &heredoc.text,
                depth,
                Some(source),
                Some(correlations),
                language_bodies,
            )?);
        }
        if !heredoc.quoted && (!emit_body || source == HeredocSource::Language) {
            // Even a conservatively retained language body has outer-shell expansions.
            for span in substitution_spans(&heredoc.text) {
                found.extend(subjects(
                    &span,
                    depth + 1,
                    None,
                    Some(correlations),
                    language_bodies,
                )?);
            }
        }
    }
    Ok(found)
}

/// Whether a substitution that opens in a token closes at or past that token's end.
fn splits_substitution(text: &ShellText<'_>, spans: &[(usize, usize)], depth: usize) -> bool {
    let mut split = false;
    for &(start, end) in spans {
        let window = text.slice(0, end);
        let mut cursor = start;
        while cursor < end {
            let from = text.slice(0, cursor).len();
            let Some(found) = SUBSTITUTION_OPENING.find_at(window, from) else {
                break;
            };
            let opening = window[..found.start()].chars().count();
            let after = window[..found.end()].chars().count();
            let tick = text.at(opening) == Some('`');
            match substitution_end(text, after, tick, depth + 1) {
                Ok(close) => {
                    split |= close >= end;
                    // A delimited outer body contains its nested substitutions too.
                    cursor = close + 1;
                }
                Err(_) => cursor = after,
            }
        }
    }
    split
}

/// A segment candidate's own subjects: a subshell group's body resolved on its own, then the
/// candidate with its substitutions resolved.
fn group_subjects(
    candidate: &str,
    depth: usize,
    correlations: &mut Vec<String>,
    language_bodies: LanguageBodies,
    runs_output: bool,
) -> Fallible<Vec<String>> {
    let group_scan = scan_shell_command(candidate, ShellDialect::Bash)?;
    let text = ShellText::new(candidate);
    let mut found = Vec::new();
    let mut inner_spans = Vec::new();
    for stage in pipeline_stages(&group_scan.tokens) {
        let Some(&head) = command_tokens(&group_scan.tokens, &stage).first() else {
            continue;
        };
        if group_scan.tokens[head].quoted {
            continue;
        }
        let opening = group_scan.spans[head].0;
        if text.starts(opening, "(") && !text.starts(opening, "((") {
            let Ok(end) = substitution_end(&text, opening + 1, false, depth + 1) else {
                continue;
            };
            found.extend(subjects(
                text.slice(opening + 1, end),
                depth + 1,
                None,
                Some(correlations),
                language_bodies,
            )?);
            inner_spans.push((opening + 1, end));
        }
    }
    // In a data run a group contributes only its recursed subjects. The scanner hides the
    // group's heredocs, so its literal text would re-expose a body.
    let mut emitted: Vec<char> = text.chars().to_vec();
    if language_bodies == LanguageBodies::Data {
        for &(start, end) in inner_spans.iter().rev() {
            let end = end.min(emitted.len());
            emitted.drain(start.min(end)..end);
        }
    }
    let emitted: String = emitted.into_iter().collect();
    if runs_output {
        found.push(emitted);
    } else {
        found.extend(resolve_substitutions(
            &emitted,
            depth,
            correlations,
            language_bodies,
        )?);
    }
    Ok(found)
}

/// Extract each command substitution into independent executable subjects
/// (`_resolve_substitutions`).
///
/// The owner keeps empty substitution delimiters, so word boundaries survive without the
/// body's quote context. An owner with resolved bodies is also kept in `correlations` for
/// patterns that correlate a command with its argument text. A body that cannot be
/// delimited stays whole, and single quotes make a substitution literal text.
pub(super) fn resolve_substitutions(
    subject: &str,
    depth: usize,
    correlations: &mut Vec<String>,
    language_bodies: LanguageBodies,
) -> Fallible<Vec<String>> {
    let whole = || Ok(vec![subject.to_owned()]);
    let text = ShellText::new(subject);
    let chars = text.chars();
    let mut out = String::new();
    let mut correlated = String::new();
    let mut executed = Vec::new();
    let mut has_correlation = false;
    // `$` marks an ANSI-C quote.
    let mut quote: Option<char> = None;
    let mut index = 0;
    let mut line_start = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\\' && quote != Some('\'') {
            let escaped = slice(chars, index, index + 2);
            out.push_str(&escaped);
            correlated.push_str(&escaped);
            index += 2;
            continue;
        }
        let opening = if ch == '$' || (quote.is_none() && matches!(ch, '<' | '>')) {
            joined_prefix_end(&text, index, &format!("{ch}("))
        } else {
            None
        };
        if !matches!(quote, Some('\'' | '$')) && (opening.is_some() || ch == '`') {
            let tick = ch == '`';
            let start = if tick {
                index + 1
            } else {
                opening.unwrap_or(index + 1)
            };
            let Ok(end) = substitution_end(&text, start, tick, depth + 1) else {
                return whole();
            };
            let mut body = slice(chars, start, end);
            if tick {
                body = backtick_body(&body);
            }
            let bodies = if body.is_empty() {
                Vec::new()
            } else {
                subjects(&body, depth + 1, None, Some(correlations), language_bodies)?
            };
            let closing = chars.get(end).map(char::to_string).unwrap_or_default();
            if !tick && matches!(ch, '<' | '>') {
                // Keep the process target in its owner: it determines whether a heredoc is
                // executable. Its body is resolved independently too.
                executed.extend(bodies);
                let target = slice(chars, index, end + 1);
                out.push_str(&target);
                correlated.push_str(&target);
                index = end + 1;
                continue;
            }
            has_correlation |= !bodies.is_empty();
            let prefix = slice(chars, index, start);
            out.push_str(&prefix);
            out.push_str(&closing);
            let mut projection = bodies.join(" ");
            if tick {
                // The projection is inside backquotes again, so restore that escape layer.
                projection = PROJECTION_ESCAPE
                    .replace_all(&projection, r"\$1")
                    .into_owned();
            }
            executed.extend(bodies);
            correlated.push_str(&prefix);
            correlated.push_str(&projection);
            correlated.push_str(&closing);
            index = end + 1;
            continue;
        }
        let ansi_c = match quote {
            Some(_) => false,
            None => match opens_ansi_c_quote(chars, index) {
                Ok(opens) => opens,
                Err(_) => return whole(),
            },
        };
        if ansi_c {
            quote = Some('$');
            out.push_str("$'");
            correlated.push_str("$'");
            index += 2;
            continue;
        }
        if matches!(ch, '"' | '\'') {
            match quote {
                None => quote = Some(ch),
                Some(open) if open == ch || (open == '$' && ch == '\'') => quote = None,
                Some(_) => {}
            }
        } else if quote.is_none()
            && ch == '#'
            && (index == 0 || " \t\n;|&(".contains(chars[index - 1]))
        {
            index = text.find(index, chars.len(), '\n').unwrap_or(chars.len());
            continue;
        }
        if ch == '\n' && quote.is_none() {
            // Comments and ANSI-C quotes can diverge from this lightweight tracker; keep
            // the complete subject for conservative matching.
            let Ok(line) = scan_shell_command(text.slice(line_start, index), ShellDialect::Bash)
            else {
                return whole();
            };
            let end = skip_heredocs(&text, &line.tokens, index + 1);
            out.push_str(text.slice(index, end));
            // The owner is rescanned with its heredocs intact; the correlation must not
            // reintroduce their literal bodies.
            correlated.push(ch);
            index = end;
            line_start = end;
            continue;
        }
        out.push(ch);
        correlated.push(ch);
        index += 1;
    }
    if has_correlation {
        correlations.push(correlated);
    }
    let mut resolved = vec![out];
    resolved.extend(executed);
    Ok(resolved)
}
