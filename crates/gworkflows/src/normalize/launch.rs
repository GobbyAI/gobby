//! The stdin and pipe readers of `src/gobby/hooks/provider_launch_guard.py`, and the
//! guard itself: whether a stage reads its stdin as a shell or Python program, whether a
//! pipe's downstream stages hand piped text to one, and whether a command runs a provider.
//!
//! This is a bounded workflow reading, not a shell interpreter. [`Reading::Native`] widens
//! what counts as a shell consumer for command matching: more shell names, case-folded,
//! behind `busybox` or a compound-command keyword. The Python reading stays exact.

mod admin;
mod guard;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

#[cfg(feature = "test-support")]
pub(crate) use guard::{EXPANSION_REFERENCE, FD_ALIAS, INPUT_REDIRECT, OPAQUE_MARKER};
pub use guard::{LaunchVerdict, PythonParser, provider_launch_verdict};

use super::interpreters::inline_interpreter_parts;
use super::sed::sed_executes_input;
use super::shell::{
    ShellDialect, ShellParseError, ShellToken, is_fd_duplication_token,
    is_shell_input_redirection_token, is_shell_output_redirection_token, scan_shell_command,
};
use super::syntax::providers::{is_identifier, prepare};
use super::words::{UnwrapOptions, unwrap};

/// The shells whose stdin and `-c` operands this reader follows (`_SHELLS`).
const SHELLS: [&str; 5] = ["sh", "bash", "zsh", "dash", "ksh"];
/// The shells the native reading follows.
const NATIVE_SHELLS: [&str; 10] = [
    "sh", "bash", "zsh", "dash", "ksh", "fish", "mksh", "ash", "yash", "posh",
];
/// Compound-command words that can open a statement before the command it runs.
const STATEMENT_KEYWORDS: [&str; 9] = [
    "if", "then", "elif", "else", "while", "until", "do", "!", "{",
];
const MAX_DEPTH: usize = 24;

pub(crate) static PYTHON_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\Apython(?:3(?:\.\d+)?)?\z").expect("python name pattern"));
pub(crate) static GROUP_MARKER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A__gobby_group_([0-9]+)__\z").expect("group marker pattern"));
pub(crate) static PROCESS_OUTPUT_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A__gobby_process_output_([0-9]+)__\z").expect("process output marker pattern")
});
pub(crate) static PROCESS_INPUT_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A__gobby_process_input_([0-9]+)__\z").expect("process input marker pattern")
});

/// Which shell consumers a reading recognizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reading {
    /// `provider_launch_guard.py` exactly.
    Python,
    /// The wider native set, for stdin-fed shell matching.
    Native,
}

impl Reading {
    /// The words as this reading names their command: natively without leading
    /// compound-command keywords or `busybox`, the command as a case-folded base name.
    fn words(self, words: &[String]) -> Cow<'_, [String]> {
        if self == Self::Python {
            return Cow::Borrowed(words);
        }
        let mut rest = words;
        while rest
            .first()
            .is_some_and(|word| STATEMENT_KEYWORDS.contains(&word.as_str()))
        {
            rest = &rest[1..];
        }
        if rest
            .first()
            .is_some_and(|word| basename(word).to_lowercase() == "busybox")
        {
            rest = &rest[1..];
        }
        let mut words = rest.to_vec();
        if let Some(first) = words.first_mut() {
            *first = basename(first).to_lowercase();
        }
        Cow::Owned(words)
    }

    fn shell(self, name: &str) -> bool {
        match self {
            Self::Python => SHELLS.contains(&name),
            Self::Native => NATIVE_SHELLS.contains(&name),
        }
    }
}

/// How a stream's consumer is read: as a shell named by `reading` or as Python reading its
/// program from stdin, with nested scripts scanned in `dialect`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Reader {
    pub(crate) reading: Reading,
    pub(crate) python: bool,
    pub(crate) dialect: ShellDialect,
    /// Read zsh short loops through to the command they run, as the launch guard does.
    pub(crate) short_loops: bool,
}

impl Reader {
    /// A Bash shell consumer as `reading` names one, the reader command matching uses.
    pub(crate) const fn shell(reading: Reading) -> Self {
        Self {
            reading,
            python: false,
            dialect: ShellDialect::Bash,
            short_loops: false,
        }
    }

    /// The words a segment runs, or `None` past the short-loop bound.
    pub(crate) fn words(self, tokens: &[ShellToken]) -> Option<Vec<String>> {
        let words = unwrapped_words(tokens);
        if self.short_loops {
            short_loop_command(words)
        } else {
            Some(words)
        }
    }
}

/// The shell functions one evaluated command has defined, with the memo of whether each
/// definition consumes its stdin (`_function_consumer_memo`).
#[derive(Default)]
pub(crate) struct Functions {
    definitions: HashMap<String, String>,
    memo: HashMap<(String, bool, ShellDialect), Option<bool>>,
}

impl Functions {
    /// Define `name`; a new definition can change what any other one consumes.
    pub(crate) fn define(&mut self, name: &str, body: &str) {
        self.definitions.insert(name.to_owned(), body.to_owned());
        self.memo.clear();
    }

    pub(crate) fn definition(&self, name: &str) -> Option<&str> {
        self.definitions.get(name).map(String::as_str)
    }
}

pub(crate) fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// The words a segment runs, without its redirections and their targets.
pub(crate) fn executable_words(tokens: &[ShellToken]) -> Vec<String> {
    let mut words = Vec::new();
    let mut skip = false;
    for token in tokens {
        if skip {
            skip = false;
        } else if is_fd_duplication_token(token) {
            continue;
        } else if is_shell_input_redirection_token(token)
            || is_shell_output_redirection_token(token)
        {
            skip = true;
        } else {
            words.push(token.value.clone());
        }
    }
    words
}

pub(crate) fn unwrapped_words(tokens: &[ShellToken]) -> Vec<String> {
    unwrap(&executable_words(tokens), UnwrapOptions::default()).words
}

/// The command a zsh short loop runs: `repeat WORD command`, and `for NAME… (LIST)
/// command` (also `foreach`), whose list is a group or loop-list marker once prepared.
/// Each prefix is stripped and the rest unwrapped again; a prefix past the `MAX_DEPTH`th
/// gives the reading up (`None`).
pub(crate) fn short_loop_command(mut words: Vec<String>) -> Option<Vec<String>> {
    let mut stripped = 0;
    loop {
        let body = match words.first().map(String::as_str) {
            Some("repeat") => 2,
            Some("for" | "foreach") => {
                let marker = words
                    .iter()
                    .skip(1)
                    .position(|word| GROUP_MARKER.is_match(word) || word == "__gobby_loop_list__");
                match marker {
                    Some(names)
                        if names > 0 && words[1..=names].iter().all(|word| is_identifier(word)) =>
                    {
                        names + 2
                    }
                    _ => return Some(words),
                }
            }
            _ => return Some(words),
        };
        if words.len() <= body {
            return Some(words);
        }
        if stripped == MAX_DEPTH {
            return None;
        }
        stripped += 1;
        words = unwrap(&words[body..], UnwrapOptions::default()).words;
    }
}

pub(crate) fn separator(token: &ShellToken) -> bool {
    !token.quoted && matches!(token.value.as_str(), ";" | "|" | "&" | "&&" | "||" | "\n")
}

/// Whether `words` run a shell that reads its program from stdin (`_shell_stdin`).
pub(crate) fn shell_stdin(words: &[String]) -> bool {
    reads_stdin(words, Reading::Python)
}

/// Whether `words` run a shell, as `reading` names one, that reads its program from stdin.
pub(crate) fn reads_stdin(words: &[String], reading: Reading) -> bool {
    let words = reading.words(words);
    let Some(first) = words.first() else {
        return false;
    };
    let name = basename(first);
    if matches!(name, "source" | ".") {
        return words.get(1).is_some_and(|word| word == "/dev/stdin");
    }
    if !reading.shell(name) {
        return false;
    }
    let mut args = words[1..].iter();
    while let Some(word) = args.next() {
        if matches!(
            word.as_str(),
            "-o" | "+o" | "-O" | "+O" | "--rcfile" | "--init-file"
        ) {
            args.next();
            continue;
        }
        if word.starts_with(['-', '+']) {
            let short = word.starts_with('-') && !word.starts_with("--");
            if short && word.contains('c') {
                return false;
            }
            if short && word.contains('s') {
                return true;
            }
        } else {
            return word == "/dev/stdin";
        }
    }
    true
}

/// The pipes of pipelines that define a function, whose downstream names may change
/// meaning (`_pipeline_definition_pipes`). Their consumption fails closed.
pub(crate) fn pipeline_definition_pipes(tokens: &[ShellToken]) -> HashSet<usize> {
    let mut result = HashSet::new();
    let mut pipes = Vec::new();
    let mut defines = false;
    let mut start = 0;
    for end in 0..=tokens.len() {
        if end < tokens.len() && !separator(&tokens[end]) {
            continue;
        }
        let words = unwrapped_words(&tokens[start..end]);
        defines |= words.first().is_some_and(|first| {
            first.contains("(){")
                || (first.ends_with("()")
                    && words[1..].iter().any(|word| GROUP_MARKER.is_match(word)))
        });
        let value = tokens.get(end).map(|token| token.value.as_str());
        if value == Some("|") {
            pipes.push(end);
        } else if value == Some("\n") && start == end && !pipes.is_empty() {
            // A newline immediately after a pipe continues that pipeline.
        } else {
            if defines {
                result.extend(pipes.drain(..));
            }
            pipes.clear();
            defines = false;
        }
        start = end + 1;
    }
    result
}

/// Whether each pipe's downstream stages consume the piped text, cached by pipe token
/// index across one command's stages.
#[derive(Clone)]
pub(crate) struct PipeConsumers(HashMap<usize, bool>);

impl PipeConsumers {
    /// Pipes of a defining pipeline read as consuming.
    pub(crate) fn from_definitions(pipes: HashSet<usize>) -> Self {
        Self(pipes.into_iter().map(|pipe| (pipe, true)).collect())
    }
}

/// Whether the pipe at `end`, if any, feeds a stage that runs its stdin as a shell
/// (`_piped_to_shell` with no expansions, Bash, at depth 0).
pub(crate) fn piped_to_shell(
    tokens: &[ShellToken],
    end: usize,
    cache: &mut PipeConsumers,
) -> Result<bool, ShellParseError> {
    piped_to(
        tokens,
        end,
        &[],
        0,
        Reader::shell(Reading::Python),
        &mut Functions::default(),
        cache,
    )
}

/// Whether the pipe at `end`, if any, feeds a stage that consumes its stdin as `reader`
/// reads one (`_piped_to_shell`).
pub(crate) fn piped_to(
    tokens: &[ShellToken],
    mut end: usize,
    expansions: &[String],
    depth: usize,
    reader: Reader,
    functions: &mut Functions,
    cache: &mut PipeConsumers,
) -> Result<bool, ShellParseError> {
    if let Some(&consumes) = cache.0.get(&end) {
        return Ok(consumes);
    }
    let query = end;
    let mut stages = Vec::new();
    while tokens.get(end).is_some_and(|token| token.value == "|") {
        let pipe = end;
        let mut start = end + 1;
        while tokens
            .get(start)
            .is_some_and(|token| !token.quoted && token.value == "\n")
        {
            start += 1;
        }
        end = start;
        while end < tokens.len() && !separator(&tokens[end]) {
            end += 1;
        }
        stages.push((pipe, &tokens[start..end]));
    }
    let mut downstream = false;
    for (pipe, stage) in stages.into_iter().rev() {
        downstream = downstream || consumes(stage, expansions, depth, reader, functions)?;
        cache.0.insert(pipe, downstream);
    }
    Ok(cache.0.get(&query).copied().unwrap_or(false))
}

/// The token ranges of the stages the pipe at `end`, if any, feeds. `|&` pipes too.
/// Each is found as it is asked for, so a caller can stop at the first that settles it.
pub(crate) fn piped_stages(
    tokens: &[ShellToken],
    mut end: usize,
) -> impl Iterator<Item = (usize, usize)> + '_ {
    let unquoted = |index: usize, value: &str| {
        tokens
            .get(index)
            .is_some_and(|token| !token.quoted && token.value == value)
    };
    std::iter::from_fn(move || {
        if !unquoted(end, "|") {
            return None;
        }
        let mut start = end + 1;
        if unquoted(start, "&") {
            start += 1;
        }
        while unquoted(start, "\n") {
            start += 1;
        }
        end = start;
        while end < tokens.len() && !separator(&tokens[end]) {
            end += 1;
        }
        Some((start, end))
    })
}

/// Whether the pipe at `end`, if any, feeds a stage the native reading sees run its stdin
/// as a shell. Each consumer is judged with the `expansions` of the prepared command its
/// tokens come from.
pub(crate) fn native_piped_to_shell(
    tokens: &[ShellToken],
    end: usize,
    expansions: &[String],
) -> Result<bool, ShellParseError> {
    for (start, end) in piped_stages(tokens, end) {
        if segment_consumes(&tokens[start..end], expansions, 0, Reading::Native)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a segment runs the text it reads as shell code (`_segment_consumes` for a
/// Bash shell consumer with no function definitions).
pub(crate) fn segment_consumes(
    segment: &[ShellToken],
    expansions: &[String],
    depth: usize,
    reading: Reading,
) -> Result<bool, ShellParseError> {
    consumes(
        segment,
        expansions,
        depth,
        Reader::shell(reading),
        &mut Functions::default(),
    )
}

/// Whether a segment runs the text it reads as `reader` reads a program
/// (`_segment_consumes`).
pub(crate) fn consumes(
    segment: &[ShellToken],
    expansions: &[String],
    depth: usize,
    reader: Reader,
    functions: &mut Functions,
) -> Result<bool, ShellParseError> {
    // Past the short-loop bound the stage may run anything: fail closed.
    let Some(unwrapped) = reader.words(segment) else {
        return Ok(true);
    };
    let words = reader.reading.words(&unwrapped);
    let name = words.first().map(|first| basename(first));
    if !reader.python && matches!(name, Some("sed" | "gsed")) && sed_executes_input(&words) {
        return Ok(true);
    }
    let definition = words
        .first()
        .and_then(|first| functions.definition(first))
        .map(str::to_owned);
    if let Some(definition) = definition {
        let key = (definition, reader.python, reader.dialect);
        if let Some(&known) = functions.memo.get(&key) {
            return Ok(known == Some(true));
        }
        // A recursive reference in progress is non-consuming.
        functions.memo.insert(key.clone(), None);
        let consumes = stream_consumes_as(&key.0, depth + 1, reader, functions)?;
        functions.memo.insert(key, Some(consumes));
        return Ok(consumes);
    }
    let stdin = if reader.python {
        python_program(&words).stdin
    } else {
        reads_stdin(&words, reader.reading)
    };
    if stdin {
        return Ok(true);
    }
    if !reader.python
        && let Some(script) = shell_script(&words, reader.reading)
        && depth < MAX_DEPTH
        && stream_consumes_as(&script, depth + 1, reader, functions)?
    {
        return Ok(true);
    }
    for word in words.iter() {
        if let Some(body) = indexed(&GROUP_MARKER, word, expansions)
            && stream_consumes_as(body, depth + 1, reader, functions)?
        {
            return Ok(true);
        }
    }
    process_output_consumed(segment, &words, expansions, depth, reader, functions)
}

/// The expansion a marker word names, when its index is in range.
pub(crate) fn indexed<'a>(marker: &Regex, word: &str, expansions: &'a [String]) -> Option<&'a str> {
    let index = marker.captures(word)?[1].parse::<usize>().ok()?;
    expansions.get(index).map(String::as_str)
}

/// Whether any statement of `command` consumes its stdin as a Bash shell
/// (`_stream_consumes`).
pub(crate) fn stream_consumes(
    command: &str,
    depth: usize,
    reading: Reading,
) -> Result<bool, ShellParseError> {
    stream_consumes_as(
        command,
        depth,
        Reader::shell(reading),
        &mut Functions::default(),
    )
}

/// Whether any statement of `command` consumes its stdin as `reader` reads one.
pub(crate) fn stream_consumes_as(
    command: &str,
    depth: usize,
    reader: Reader,
    functions: &mut Functions,
) -> Result<bool, ShellParseError> {
    if depth > MAX_DEPTH {
        return Ok(true);
    }
    let (prepared, expansions) = prepare(command, depth, false)?;
    let tokens = scan_shell_command(&prepared, reader.dialect)?.tokens;
    let mut start = 0;
    for end in 0..=tokens.len() {
        if end == tokens.len() || separator(&tokens[end]) {
            if consumes(&tokens[start..end], &expansions, depth, reader, functions)? {
                return Ok(true);
            }
            start = end + 1;
        }
    }
    Ok(false)
}

/// Whether a `>(…)` the segment writes to, through a redirect or as a tee operand,
/// consumes that output as a Bash shell (`_process_output_to_shell`).
pub(crate) fn process_output_to_shell(
    segment: &[ShellToken],
    words: &[String],
    expansions: &[String],
    depth: usize,
    reading: Reading,
) -> Result<bool, ShellParseError> {
    process_output_consumed(
        segment,
        words,
        expansions,
        depth,
        Reader::shell(reading),
        &mut Functions::default(),
    )
}

/// Whether a `>(…)` the segment writes to consumes that output as `reader` reads one.
pub(crate) fn process_output_consumed(
    segment: &[ShellToken],
    words: &[String],
    expansions: &[String],
    depth: usize,
    reader: Reader,
    functions: &mut Functions,
) -> Result<bool, ShellParseError> {
    let tee = words.first().is_some_and(|first| basename(first) == "tee");
    for pair in segment.windows(2) {
        if !(tee || is_shell_output_redirection_token(&pair[0])) {
            continue;
        }
        if let Some(body) = indexed(&PROCESS_OUTPUT_MARKER, &pair[1].value, expansions)
            && stream_consumes_as(body, depth + 1, reader, functions)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The `-c` script of a shell invocation (`_shell_script`), as `reading` names a shell.
pub(crate) fn shell_script(words: &[String], reading: Reading) -> Option<String> {
    let words = reading.words(words);
    if !reading.shell(basename(words.first()?)) {
        return None;
    }
    for (index, arg) in words.iter().enumerate().skip(1) {
        if arg == "--" {
            break;
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg.contains('c') {
            let mut script = &words[index + 1..];
            if script.first().is_some_and(|word| word == "--") {
                script = &script[1..];
            }
            return script.first().cloned();
        }
    }
    None
}

/// A Python invocation's inline code, stdin mode and module argv (`_python_program`).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PythonProgram {
    pub(crate) code: Option<String>,
    pub(crate) stdin: bool,
    pub(crate) module_args: Vec<String>,
}

/// Read a Python command line up to its program, stopping at a file operand.
pub(crate) fn python_program(words: &[String]) -> PythonProgram {
    let mut parts = inline_interpreter_parts(words);
    if parts.is_empty() && words.len() >= 2 && words[0] == "uv" && words[1] == "run" {
        parts = words
            .iter()
            .position(|word| python_name(word))
            .map(|index| words[index..].to_vec())
            .unwrap_or_default();
    }
    if !parts.first().is_some_and(|first| python_name(first)) {
        return PythonProgram::default();
    }
    let stdin = PythonProgram {
        stdin: true,
        ..PythonProgram::default()
    };
    let mut args = &parts[1..];
    while let Some(option) = args.first() {
        if option == "-" {
            return stdin;
        }
        if option == "--" {
            return if args.len() == 1 || args[1] == "-" {
                stdin
            } else {
                PythonProgram::default()
            };
        }
        if option == "--check-hash-based-pycs" {
            args = args.get(2..).unwrap_or_default();
            continue;
        }
        if option.starts_with("--") || !option.starts_with('-') {
            return PythonProgram::default();
        }
        let flags: Vec<char> = option.chars().skip(1).collect();
        let mut consumed = 1;
        for (offset, &flag) in flags.iter().enumerate() {
            let rest: String = flags[offset + 1..].iter().collect();
            if "hV?".contains(flag) {
                return PythonProgram::default();
            }
            if flag == 'm' {
                let mut module_args = Vec::new();
                if !rest.is_empty() {
                    module_args.push(rest);
                }
                module_args.extend(args[1..].iter().cloned());
                return PythonProgram {
                    module_args,
                    ..PythonProgram::default()
                };
            }
            if flag == 'c' {
                let code = if rest.is_empty() {
                    args.get(1).cloned()
                } else {
                    Some(rest)
                };
                return PythonProgram {
                    code,
                    ..PythonProgram::default()
                };
            }
            if "WX".contains(flag) {
                consumed = if rest.is_empty() { 2 } else { 1 };
                break;
            }
            if !"bBdEiIOPqRsSuvx".contains(flag) {
                return PythonProgram::default();
            }
        }
        args = args.get(consumed..).unwrap_or_default();
    }
    stdin
}

/// Whether a command word names a Python interpreter (`_python_name`).
pub(crate) fn python_name(word: &str) -> bool {
    PYTHON_NAME.is_match(basename(word))
}
