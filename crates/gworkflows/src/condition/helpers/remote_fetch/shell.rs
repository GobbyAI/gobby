//! Lexical facts shared by the two phases of remote-output classification.

use std::collections::{BTreeSet, HashMap};

use crate::condition::value::decimal;
use crate::normalize::paths::normpath;
use crate::normalize::pyre::py_isspace;
use crate::normalize::words::{UnwrapOptions, option_word_count, unwrap};
use crate::normalize::{
    AsToken, HeredocBody, ShellDialect, ShellParseError, ShellScan, ShellText, ShellToken,
    backtick_body, command_tokens, kept_after_redirections, opens_ansi_c_quote, pipeline_stages,
    scan_shell_command, shell_command_name, shell_execution, split_segments, substitution_end,
};

use super::{ScanError, ScanResult};

const INPUT_LIMIT: usize = 64 * 1024;
const RENDER_LIMIT: usize = 2 * INPUT_LIMIT;
pub(super) const FETCHERS: [&str; 2] = ["curl", "wget"];
pub(super) const DECLARATIONS: [&str; 5] = ["export", "local", "declare", "readonly", "typeset"];
const DATA_CONSUMERS: &[&str] = &[
    "echo",
    "printf",
    "[",
    "test",
    "jq",
    "cat",
    "diff",
    "tee",
    "grep",
    "egrep",
    "fgrep",
    "head",
    "tail",
    "wc",
    "sort",
    "uniq",
    "cut",
    "tr",
    "base64",
    "sha256sum",
    "shasum",
    "md5sum",
    "md5",
    "xxd",
    "od",
];
const WRAPPERS: &[&str] = &[
    "env", "sudo", "command", "exec", "nohup", "nice", "timeout", "time", "xargs", "setsid",
    "doas", "busybox",
];
const AWK: &[&str] = &["awk", "gawk", "mawk", "nawk"];
const CAPTURE_PREFIX: &str = "__gobby_fetch_capture_";

regexes! {
    pub(super) ASSIGNMENT: r"\A([A-Za-z_][A-Za-z0-9_]*)=";
    pub(super) NAME: r"[A-Za-z_][A-Za-z0-9_]*";
    pub(super) FULL_NAME: r"\A[A-Za-z_][A-Za-z0-9_]*\z";
    pub(super) REDIRECTION: r"\A(\d*)(<<<|<<-|<<|<>|<|>>|>|>\||&>)\z";
    POSSIBLE_FETCH: r"(?:\A|[^\p{L}\p{N}_])(?:curl|wget)(?:\z|[^\p{L}\p{N}_])";
    VARIABLE: r"\A\$(?:([A-Za-z_][A-Za-z0-9_]*)|\{([^}]*)\})";
    OPEN_DESCRIPTOR: r"\A(\d+|\{[A-Za-z_][\p{L}\p{N}_]*\})[<>]";
    DUP_OPERAND: r#"\A(?:'[^']*'|"(?:\\[^\n]|[^"\\])*"|\\[^\n]|[^\s\x1c-\x1f;|&()"'\\])+"#;
    EXPLICIT_DESCRIPTOR: r"(?:\A|[\s\x1c-\x1f;|&()])\d+\z";
    PROC_DESCRIPTOR: r"\A/proc/[^/]+/fd/(\d+)\z";
    AWK_ATTACHED: r"\A-[Fv][^\n]";
    AWK_EFFECT: r"[|>@]|\bsystem\b";
    AWK_QUOTING: r"[\s\x1c-\x1f]|\$[A-Za-z_{(]";
    PRINTF_ASSIGN: r"\A-[a-zA-Z]*v";
    TAR_COMMAND: r"\A-[a-zA-Z]*I";
    DECLARATION_DATA: r"\A-[rxg]+\z";
    PYTHON: r"\Apython(?:\d+(?:\.\d+)*)?\z";
    PYTHON_FLAGS: r"\A-[bBdEiIOPqRsSuvx]+\z";
    CURL_OUTPUT: r"\A-[a-zA-Z]*o\z";
    WGET_OUTPUT: r"\A-[a-zA-Z]*O\z";
}

#[derive(Default)]
pub(super) struct Capture {
    pub(super) body: String,
    pub(super) variable: bool,
    pub(super) arithmetic: bool,
    pub(super) output_sink: bool,
}

pub(super) type Captures = Vec<(String, Capture)>;

pub(super) fn contains_capture(word: &str, captures: &Captures) -> bool {
    captures
        .iter()
        .any(|(marker, _)| word.contains(marker.as_str()))
}

pub(super) fn check_input_length(command: &str) -> ScanResult<()> {
    if command.len() > INPUT_LIMIT && command.chars().nth(INPUT_LIMIT).is_some() {
        return Err(ScanError::LengthLimit);
    }
    Ok(())
}

pub(super) fn possible_fetch(command: &str) -> bool {
    if check_input_length(command).is_err() {
        return true;
    }
    let decoded = command.replace(['\\', '"', '\''], "");
    POSSIBLE_FETCH.is_match(&decoded)
        || scan_shell_command(command, ShellDialect::Bash).is_ok_and(|scan| {
            scan.tokens
                .iter()
                .any(|token| POSSIBLE_FETCH.is_match(&token.value))
        })
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Quote {
    #[default]
    None,
    Single,
    Double,
    Ansi,
}

impl Quote {
    fn expands(self) -> bool {
        matches!(self, Self::None | Self::Double)
    }

    fn consume(&mut self, ch: char) {
        *self = match (*self, ch) {
            (Self::None, '\'') => Self::Single,
            (Self::None, '"') => Self::Double,
            (Self::Single | Self::Ansi, '\'') | (Self::Double, '"') => Self::None,
            _ => *self,
        };
    }
}

fn comment_boundary(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | ';' | '|' | '&' | '(')
}

pub(super) fn higher_descriptor(word: &str) -> bool {
    word.bytes().all(|byte| byte.is_ascii_digit()) && descriptor_above_two(word)
}

fn descriptor_above_two(number: &str) -> bool {
    let mut significant = number
        .chars()
        .filter_map(decimal)
        .skip_while(|&digit| digit == 0);
    significant
        .next()
        .is_some_and(|digit| digit > 2 || significant.next().is_some())
}

pub(super) fn capture_words(
    command: &str,
    mut descriptor_hazard: Option<&mut bool>,
) -> ScanResult<(String, Captures)> {
    check_input_length(command)?;
    let scan = scan_shell_command(command, ShellDialect::Bash)?;
    let heredocs: HashMap<_, _> = scan
        .heredocs
        .iter()
        .filter(|body| body.end > body.start)
        .map(|body| (body.start, body.end))
        .collect();
    let text = ShellText::new(command);
    let prefix = capture_prefix(command);
    let mut captures = Vec::new();
    let mut rendered = String::with_capacity(command.len().min(RENDER_LIMIT));
    let mut quote = Quote::None;
    let mut index = 0;
    while let Some(ch) = text.at(index) {
        if let Some(&end) = heredocs.get(&index) {
            append_rendered(&mut rendered, text.slice(index, end))?;
            index = end;
            continue;
        }
        if ch == '\\' && quote != Quote::Single {
            append_rendered(&mut rendered, text.slice(index, index + 2))?;
            index += 2;
            continue;
        }
        if quote == Quote::None && opens_ansi_c_quote(text.chars(), index)? {
            quote = Quote::Ansi;
            append_rendered(&mut rendered, "$'")?;
            index += 2;
            continue;
        }
        let previous = index.checked_sub(1).and_then(|index| text.at(index));
        if quote == Quote::None && ch == '#' && previous.is_none_or(comment_boundary) {
            let end = text.find(index, text.len(), '\n').unwrap_or(text.len());
            append_rendered(&mut rendered, text.slice(index, end))?;
            index = end;
            continue;
        }
        if quote == Quote::None {
            if let Some(hazard) = descriptor_hazard.as_deref_mut()
                && previous.is_none_or(|ch| comment_boundary(ch) || ch == ')')
                && let Some(opened) = OPEN_DESCRIPTOR.captures(text.slice(index, text.len()))
            {
                *hazard |= opened[1].starts_with('{') || descriptor_above_two(&opened[1]);
            }
            if matches!(text.slice(index, index + 2), "<&" | ">&") {
                let start = (index + 2..text.len())
                    .find(|&offset| !py_isspace(text.chars()[offset]))
                    .unwrap_or(text.len());
                let operand = DUP_OPERAND
                    .find(text.slice(start, text.len()))
                    .ok_or(ShellParseError::UnclosedWordExpansion)?
                    .as_str();
                let scanned = scan_shell_command(operand, ShellDialect::Bash)?;
                let value = match scanned.tokens.as_slice() {
                    [token] => token.value.as_str(),
                    _ => "",
                };
                let descriptor = value.strip_suffix('-').unwrap_or(value);
                let literal =
                    !descriptor.is_empty() && descriptor.bytes().all(|byte| byte.is_ascii_digit());
                if let Some(hazard) = descriptor_hazard.as_deref_mut() {
                    *hazard |= value != "-" && (!literal || higher_descriptor(descriptor));
                }
                if literal {
                    if ch == '>' && !EXPLICIT_DESCRIPTOR.is_match(text.slice(0, index)) {
                        append_rendered(&mut rendered, "1")?;
                    }
                    append_rendered(&mut rendered, "< /dev/fd/")?;
                    append_rendered(&mut rendered, descriptor)?;
                    index = start + operand.chars().count();
                    continue;
                }
            }
        }
        if quote.expands() {
            let opening = text.starts(index, "$(")
                || (quote == Quote::None && matches!(text.slice(index, index + 2), "<(" | ">("));
            let expanded = if text.starts(index, "$[") {
                let end = arithmetic_end(&text, index + 2)?;
                Some((
                    end + 1,
                    Capture {
                        body: text.slice(index + 2, end).to_owned(),
                        arithmetic: true,
                        ..Capture::default()
                    },
                ))
            } else if opening || ch == '`' {
                let tick = ch == '`';
                let start = index + if tick { 1 } else { 2 };
                let end = substitution_end(&text, start, tick, 1)?;
                let body = text.slice(start, end);
                Some((
                    end + 1,
                    Capture {
                        body: if tick {
                            backtick_body(body)
                        } else {
                            body.to_owned()
                        },
                        arithmetic: text.starts(index, "$(("),
                        output_sink: text.starts(index, ">("),
                        ..Capture::default()
                    },
                ))
            } else if ch == '$'
                && let Some(variable) = VARIABLE.captures(text.slice(index, text.len()))
            {
                Some((
                    index + variable[0].chars().count(),
                    Capture {
                        body: variable
                            .get(1)
                            .map_or_else(|| &variable[2], |name| name.as_str())
                            .to_owned(),
                        variable: true,
                        ..Capture::default()
                    },
                ))
            } else {
                None
            };
            if let Some((end, capture)) = expanded {
                let ordinal = captures.len().to_string();
                let marker_len = prefix
                    .len()
                    .checked_add(ordinal.len())
                    .and_then(|len| len.checked_add(2))
                    .ok_or(ScanError::LengthLimit)?;
                check_render_length(rendered.len(), marker_len)?;
                let marker = format!("{prefix}{ordinal}__");
                rendered.push_str(&marker);
                captures.push((marker, capture));
                index = end;
                continue;
            }
        }
        quote.consume(ch);
        check_render_length(rendered.len(), ch.len_utf8())?;
        rendered.push(ch);
        index += 1;
    }
    if quote != Quote::None {
        return Err(ScanError::Parse);
    }
    Ok((rendered, captures))
}

fn capture_prefix(command: &str) -> String {
    // Match from the first letter so a prefix can reuse an underscore at the
    // end of a previous occurrence. The suffix runs themselves never overlap.
    let stem = &CAPTURE_PREFIX[2..];
    let longest = command
        .match_indices(stem)
        .filter(|&(start, _)| {
            start
                .checked_sub(2)
                .and_then(|begin| command.get(begin..start))
                == Some("__")
        })
        .map(|(start, _)| {
            command.as_bytes()[start + stem.len()..]
                .iter()
                .take_while(|&&byte| byte == b'_')
                .count()
        })
        .max();
    let mut prefix = CAPTURE_PREFIX.to_owned();
    if let Some(run) = longest {
        prefix.extend(std::iter::repeat_n('_', run + 1));
    }
    prefix
}

fn check_render_length(current: usize, additional: usize) -> ScanResult<()> {
    if current
        .checked_add(additional)
        .is_none_or(|total| total > RENDER_LIMIT)
    {
        return Err(ScanError::LengthLimit);
    }
    Ok(())
}

fn append_rendered(rendered: &mut String, part: &str) -> ScanResult<()> {
    check_render_length(rendered.len(), part.len())?;
    rendered.push_str(part);
    Ok(())
}

fn arithmetic_end(text: &ShellText<'_>, mut index: usize) -> ScanResult<usize> {
    let mut level = 1;
    let mut quote = Quote::None;
    while let Some(ch) = text.at(index) {
        if ch == '\\' && quote != Quote::Single {
            index += 2;
            continue;
        }
        if quote == Quote::None && opens_ansi_c_quote(text.chars(), index)? {
            quote = Quote::Ansi;
            index += 2;
            continue;
        }
        if quote.expands() && (text.starts(index, "$(") || ch == '`') {
            let tick = ch == '`';
            index = substitution_end(text, index + if tick { 1 } else { 2 }, tick, 1)? + 1;
            continue;
        }
        if quote == Quote::None {
            match ch {
                '[' => level += 1,
                ']' => level -= 1,
                _ => {}
            }
            if level == 0 {
                return Ok(index);
            }
        }
        quote.consume(ch);
        index += 1;
    }
    Err(ScanError::Parse)
}

fn standard_word(word: &str) -> bool {
    // posixpath.dirname retains all-slash prefixes and trims other trailing slashes.
    let parent = word.rfind('/').map_or("", |last| &word[..=last]);
    let parent = if parent.bytes().all(|ch| ch == b'/') {
        parent
    } else {
        parent.trim_end_matches('/')
    };
    matches!(parent, "" | "/bin" | "/usr/bin")
}

fn execution_words(values: &[String]) -> Vec<String> {
    let words = unwrap(values, UnwrapOptions::default()).words;
    let offset = values.len() as isize - words.len() as isize;
    if values[..slice_end(values.len(), offset)]
        .iter()
        .any(|word| WRAPPERS.contains(&shell_command_name(word)) && !standard_word(word))
    {
        values.to_vec()
    } else {
        words
    }
}

pub(super) fn slice_end(length: usize, end: isize) -> usize {
    if end < 0 {
        length.saturating_sub(end.unsigned_abs())
    } else {
        length.min(end as usize)
    }
}

fn awk_program_index(words: &[String]) -> Option<usize> {
    let mut index = 1;
    while let Some(word) = words.get(index) {
        let word = word.as_str();
        if matches!(word, "-F" | "-v") {
            index += 2;
        } else if AWK_ATTACHED.is_match(word)
            || word.starts_with("--field-separator=")
            || word.starts_with("--assign=")
        {
            index += 1;
        } else if word == "--" {
            index += 1;
            break;
        } else if word.starts_with('-') {
            return None;
        } else {
            break;
        }
    }
    let program = words.get(index)?;
    if program.contains(CAPTURE_PREFIX)
        || AWK_EFFECT.is_match(program)
        || program.starts_with('~')
        || (program.contains(['*', '?', '[']) && !AWK_QUOTING.is_match(program))
    {
        None
    } else {
        Some(index)
    }
}

pub(super) fn data_consumer(words: &[String]) -> bool {
    let Some(first) = words.first().filter(|first| standard_word(first)) else {
        return false;
    };
    let name = shell_command_name(first);
    if AWK.contains(&name) {
        return awk_program_index(words).is_some();
    }
    if name == "printf"
        && words[1..]
            .iter()
            .take_while(|word| word.as_str() != "--" && word.starts_with('-'))
            .any(|word| PRINTF_ASSIGN.is_match(word))
    {
        return false;
    }
    if matches!(name, "python" | "python3") {
        return words[1..] == ["-m", "json.tool"];
    }
    if matches!(name, "tar" | "unzip") {
        if words[1..].iter().any(|word| {
            matches!(
                word.split('=').next().unwrap_or_default(),
                "--to-command" | "-I" | "--use-compress-program" | "--checkpoint-action"
            ) || TAR_COMMAND.is_match(word)
        }) {
            return false;
        }
        return name == "unzip"
            || words.get(1).is_some_and(|word| {
                word == "--extract" || word.trim_start_matches('-').contains('x')
            });
    }
    DATA_CONSUMERS.contains(&name)
}

pub(super) fn declaration_data(words: &[String]) -> bool {
    words.first().is_some_and(|first| {
        standard_word(first)
            && DECLARATIONS.contains(&shell_command_name(first))
            && words[1..]
                .iter()
                .filter(|word| word.starts_with(['-', '+']))
                .all(|word| word == "--" || DECLARATION_DATA.is_match(word))
    })
}

fn python_file_index(words: &[String]) -> Option<usize> {
    if !PYTHON.is_match(shell_command_name(words.first()?)) {
        return None;
    }
    const OPTIONS: &[&str] = &["-W", "-X", "--check-hash-based-pycs"];
    let mut index = 1;
    while let Some(word) = words.get(index) {
        if word == "--" {
            index += 1;
            break;
        }
        if !word.starts_with('-') {
            break;
        }
        if !PYTHON_FLAGS.is_match(word) && !OPTIONS.iter().any(|&option| word.starts_with(option)) {
            return None;
        }
        index += option_word_count(word, OPTIONS, false, &[]);
    }
    words
        .get(index)
        .filter(|word| word.as_str() != "-")
        .map(|_| index)
}

pub(super) fn data_argument(words: &[String], index: isize) -> bool {
    let Some(first) = words
        .first()
        .filter(|first| index != 0 && standard_word(first))
    else {
        return false;
    };
    let name = shell_command_name(first);
    if AWK.contains(&name) {
        return awk_program_index(words).is_some_and(|program| index > program as isize);
    }
    if data_consumer(words) {
        return true;
    }
    if name == "for" && words.get(2).is_some_and(|word| word == "in") {
        return index > 2;
    }
    if let Some(script) = shell_execution(words, false, false).and_then(|run| run.script_word)
        && let Some(program) = words.iter().position(|word| *word == script)
    {
        return index > program as isize;
    }
    python_file_index(words).is_some_and(|program| index > program as isize)
}

pub(super) fn file_key(word: &str) -> String {
    let path = normpath(word);
    let path = path
        .strip_prefix("//")
        .map_or(path.as_str(), |_| &path[1..]);
    if let Some(descriptor) = PROC_DESCRIPTOR.captures(path) {
        format!("/dev/fd/{}", &descriptor[1])
    } else {
        path.to_owned()
    }
}

pub(super) fn output_files(tokens: &[&ShellToken], words: &[String]) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    for pair in tokens.windows(2) {
        if !pair[0].quoted
            && matches!(
                pair[0]
                    .value
                    .trim_start_matches(|ch: char| ch.is_ascii_digit()),
                ">" | ">>" | ">|" | "&>"
            )
        {
            paths.insert(file_key(&pair[1].value));
        }
    }
    let first = words.first().map_or("", String::as_str);
    let name = shell_command_name(first);
    if FETCHERS.contains(&name) {
        let (short, long, short_flags) = if name == "curl" {
            ("-o", "--output", &*CURL_OUTPUT)
        } else {
            ("-O", "--output-document", &*WGET_OUTPUT)
        };
        for (index, word) in words.iter().enumerate().skip(1) {
            if (word == long || short_flags.is_match(word))
                && let Some(value) = words.get(index + 1)
            {
                paths.insert(file_key(value));
            }
            for option in [short, long] {
                if let Some(value) = word
                    .strip_prefix(option)
                    .and_then(|part| part.strip_prefix('='))
                {
                    paths.insert(file_key(value));
                } else if option == short
                    && let Some(value) = word.strip_prefix(option).filter(|value| !value.is_empty())
                {
                    paths.insert(file_key(value));
                }
            }
        }
    }
    if name == "tee" && standard_word(first) {
        paths.extend(
            words[1..]
                .iter()
                .filter(|word| !word.starts_with('-'))
                .map(|word| file_key(word)),
        );
    }
    paths.remove("-");
    paths.remove("/dev/null");
    paths
}

pub(super) fn interpreter(words: &[String]) -> bool {
    words.first().is_some_and(|first| {
        let name = shell_command_name(first);
        shell_execution(words, false, false).is_some()
            || name.starts_with("python")
            || matches!(
                name,
                "node" | "perl" | "ruby" | "php" | "eval" | "source" | "."
            )
    })
}

impl AsToken for &ShellToken {
    fn token(&self) -> &ShellToken {
        self
    }
}

pub(super) struct Script<'a> {
    pub(super) scan: ShellScan,
    source: ShellText<'a>,
}

pub(super) struct StageWords {
    pub(super) head: Vec<usize>,
    pub(super) values: Vec<String>,
    pub(super) protected: Vec<String>,
    pub(super) offset: isize,
    pub(super) words: Vec<String>,
}

pub(super) fn environment_wrapper(word: &str) -> bool {
    matches!(word, "env" | "/bin/env" | "/usr/bin/env")
}

impl<'a> Script<'a> {
    pub(super) fn new(rendered: &'a str) -> ScanResult<Self> {
        check_render_length(rendered.len(), 0)?;
        Ok(Self {
            scan: scan_shell_command(rendered, ShellDialect::Bash)?,
            source: ShellText::new(rendered),
        })
    }

    pub(super) fn tokens(&self, indices: &[usize]) -> Vec<&ShellToken> {
        indices
            .iter()
            .map(|&index| &self.scan.tokens[index])
            .collect()
    }

    pub(super) fn raw(&self, index: usize) -> &str {
        let (start, end) = self.scan.spans[index];
        self.source.slice(start, end)
    }

    pub(super) fn segments(&self) -> Vec<(usize, usize)> {
        split_segments(&self.scan.tokens)
    }

    pub(super) fn pipeline(&self, segment: &[usize]) -> Vec<Vec<usize>> {
        pipeline_stages(&self.tokens(segment))
            .into_iter()
            .map(|stage| stage.into_iter().map(|index| segment[index]).collect())
            .collect()
    }

    pub(super) fn command_tokens<'b>(&self, indices: &'b [usize]) -> &'b [usize] {
        command_tokens(&self.scan.tokens, indices)
    }

    pub(super) fn original_head(&self, indices: &[usize]) -> Vec<usize> {
        let stage: Vec<_> = indices
            .iter()
            .map(|&index| self.scan.tokens[index].clone())
            .collect();
        let input_kept = kept_after_redirections(&stage, false);
        let tokens: Vec<_> = input_kept
            .iter()
            .map(|&index| stage[index].clone())
            .collect();
        let output_kept: Vec<_> = kept_after_redirections(&tokens, true)
            .into_iter()
            .map(|index| indices[input_kept[index]])
            .collect();
        self.command_tokens(&output_kept).to_vec()
    }

    pub(super) fn function_definition(&self, indices: &[usize]) -> ScanResult<bool> {
        let Some(&first) = indices.first() else {
            return Ok(false);
        };
        let raw = self.raw(first);
        if ASSIGNMENT.is_match(raw) {
            return Ok(false);
        }
        if raw == "function" || raw.starts_with("()") {
            return Ok(true);
        }
        if let Some(index) = expansion_or_paren(raw, '(')? {
            return Ok(index > 0);
        }
        Ok(indices
            .get(1)
            .is_some_and(|&index| self.raw(index).starts_with('(')))
    }

    pub(super) fn stage_words(&self, indices: &[usize]) -> ScanResult<StageWords> {
        let mut head = self.original_head(indices);
        if self.function_definition(&head)?
            && let Some(brace) = head
                .iter()
                .take(4)
                .position(|&index| self.scan.tokens[index].value == "{")
        {
            head.drain(..=brace);
        }
        let mut values: Vec<_> = head
            .iter()
            .map(|&index| self.scan.tokens[index].value.clone())
            .collect();
        for _ in 0..values.len() {
            let words = execution_words(&values);
            if words.is_empty() {
                break;
            }
            let index = values
                .len()
                .checked_sub(words.len())
                .or_else(|| values.len().checked_sub(words.len() - values.len()))
                .ok_or(ShellParseError::UnclosedWordExpansion)?;
            let value = &mut values[index];
            if !self.raw(head[index]).starts_with('=') || !value.starts_with('=') {
                break;
            }
            value.remove(0);
            if value.starts_with('=') {
                break;
            }
        }
        let offset = values.len() as isize - execution_words(&values).len() as isize;
        let protected: Vec<_> = head
            .iter()
            .zip(&values)
            .enumerate()
            .map(|(index, (&token, value))| {
                if index as isize <= offset
                    && ASSIGNMENT.is_match(value)
                    && !ASSIGNMENT.is_match(self.raw(token))
                    && !values[..index].iter().any(|word| environment_wrapper(word))
                {
                    format!("__gobby_literal_assignment__:{value}")
                } else {
                    value.clone()
                }
            })
            .collect();
        let words = execution_words(&protected);
        let offset = protected.len() as isize - words.len() as isize;
        Ok(StageWords {
            head,
            values,
            protected,
            offset,
            words,
        })
    }

    pub(super) fn heredocs<'b>(
        &'b self,
        indices: &'b [usize],
    ) -> impl Iterator<Item = &'b HeredocBody> {
        self.scan
            .heredocs
            .iter()
            .filter(|body| indices.contains(&body.opener))
    }
}

fn expansion_or_paren(raw: &str, target: char) -> ScanResult<Option<usize>> {
    let text = ShellText::new(raw);
    let mut quote = Quote::None;
    let mut index = 0;
    while let Some(ch) = text.at(index) {
        if ch == '\\' && quote != Quote::Single {
            index += 2;
            continue;
        }
        if quote == Quote::None && opens_ansi_c_quote(text.chars(), index)? {
            quote = Quote::Ansi;
            index += 2;
            continue;
        }
        if (target == '(' && quote == Quote::None && ch == '(')
            || (target == '$' && quote.expands() && matches!(ch, '$' | '`'))
        {
            return Ok(Some(index));
        }
        quote.consume(ch);
        index += 1;
    }
    Ok(None)
}

pub(super) fn dynamic_command_word(word: &str) -> ScanResult<bool> {
    Ok(expansion_or_paren(word, '$')?.is_some())
}
