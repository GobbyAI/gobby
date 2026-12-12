//! The provider launch guard (`blocks_direct_provider_launch`): whether a shell command
//! runs a provider CLI directly, through a shell, a pipe, a function, a sed `e` command or
//! an inline Python process call.
//!
//! This is a bounded workflow reading, not a shell interpreter or an OS security boundary.
//! Anything it cannot read refuses with the reason it stopped.

use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

use regex::Regex;

use super::admin::{PROVIDERS, administration};
use super::{
    Functions, GROUP_MARKER, MAX_DEPTH, PROCESS_INPUT_MARKER, PipeConsumers, Reader, Reading,
    SHELLS, basename, consumes, executable_words, indexed, piped_to, pipeline_definition_pipes,
    process_output_consumed, python_program, separator, shell_stdin, unwrapped_words,
};
use crate::normalize::commands::{LeadingLiteralBindings, raw_shell_word_is_literal};
use crate::normalize::interpreters::process_commands;
use crate::normalize::pyre::py_strip;
use crate::normalize::python_source::{ModuleAst, PythonSourceError};
use crate::normalize::sed::{sed_execution, sed_file_operands};
use crate::normalize::shell::{
    HeredocBody, ShellDialect, ShellParseError, ShellToken, contains_unexpanded_shell_reference,
    scan_shell_command,
};
use crate::normalize::syntax::ShellText;
use crate::normalize::syntax::providers::prepare;
use crate::normalize::tools::is_shell_tool;

/// Executable words, less code operands and heredoc payloads, one command may hold.
const MAX_LENGTH: usize = 131_072;

pub(crate) static INPUT_REDIRECT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A([0-9]*)(<|<<<|<<-?)\z").expect("input redirect pattern"));
pub(crate) static FD_ALIAS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A([0-9]*)<&([0-9]+)\z").expect("fd alias pattern"));
/// A whole-word `$NAME` or `${NAME}`, with Python's `\w`.
pub(crate) static EXPANSION_REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A\$(?:\{([A-Za-z_][\p{L}\p{N}_]*)\}|([A-Za-z_][\p{L}\p{N}_]*))\z")
        .expect("expansion reference pattern")
});
/// A marker for text the guard cannot read, anywhere in a word.
pub(crate) static OPAQUE_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"__gobby_(?:process_input_[0-9]+|expansion)__").expect("opaque marker pattern")
});

/// Why the guard refused a command, or that it allowed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchVerdict {
    Allow,
    /// The command runs a provider CLI other than for a literal administration form.
    DirectLaunch,
    /// The guard cannot read what the command runs.
    OpaqueShell,
    /// The command nests past the guard's depth bound.
    LaunchDepth,
    /// The command's executable words pass the inspected-length bound.
    InspectedLength,
    /// An inline Python program the guard must read does not parse.
    Python(PythonSourceError),
}

/// How the guard parses an inline Python program.
pub type PythonParser = fn(&str) -> Result<ModuleAst, PythonSourceError>;

/// Whether `command`, run through the shell tool `tool`, launches a provider directly.
/// Both Bash and zsh readings are checked; the first refusal wins.
pub fn provider_launch_verdict(
    tool: &str,
    command: &str,
    initial_depth: usize,
    parse: PythonParser,
) -> LaunchVerdict {
    if !is_shell_tool(tool) || py_strip(command).is_empty() {
        return LaunchVerdict::Allow;
    }
    // Bash and zsh decode some `$'...'` escapes differently; block on either reading.
    [ShellDialect::Bash, ShellDialect::Zsh]
        .into_iter()
        .find_map(|dialect| {
            Guard {
                parse,
                memo: HashMap::new(),
            }
            .blocked(command, initial_depth, dialect, None)
        })
        .unwrap_or(LaunchVerdict::Allow)
}

/// What reads a command's output: a shell or Python program reading its stdin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Consumer {
    Shell,
    Python,
}

/// Where an inline Python program comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PythonSite {
    /// A `-c` operand: every parse error refuses.
    Inline,
    /// Text fed to a Python reading stdin: Python's reading, where a syntax error allows.
    Fed,
}

type MemoKey = (String, usize, ShellDialect, Option<Consumer>);

/// One segment of an evaluated command, with the readings its checks share.
struct Stage<'s> {
    segment: &'s [ShellToken],
    words: &'s [String],
    raw_words: &'s [String],
    raw_parts: &'s [String],
    /// The tokens of the stage piped into this one, if any.
    incoming: &'s [ShellToken],
    bodies: &'s [HeredocBody],
    expansions: &'s [String],
    depth: usize,
    dialect: ShellDialect,
}

/// One top-level check: the parser and the memo of every command evaluated so far.
struct Guard {
    parse: PythonParser,
    memo: HashMap<MemoKey, Option<LaunchVerdict>>,
}

fn reader(consumer: Consumer, dialect: ShellDialect) -> Reader {
    Reader {
        reading: Reading::Python,
        python: consumer == Consumer::Python,
        dialect,
        short_loops: true,
    }
}

impl Guard {
    /// `_blocked`: the refusal for `command`, memoized for this top-level check.
    fn blocked(
        &mut self,
        command: &str,
        depth: usize,
        dialect: ShellDialect,
        consumer: Option<Consumer>,
    ) -> Option<LaunchVerdict> {
        let key = (command.to_owned(), depth, dialect, consumer);
        if let Some(&verdict) = self.memo.get(&key) {
            return verdict;
        }
        // A malformed or over-deep command cannot earn an administrative exemption.
        let verdict = self
            .evaluate(command, depth, dialect, consumer)
            .unwrap_or(Some(LaunchVerdict::OpaqueShell));
        self.memo.insert(key, verdict);
        verdict
    }

    /// `_evaluate_blocked`: one pass over the segments, in the order Python's guard reads
    /// them, so the first refusal is the one Python meets first.
    fn evaluate(
        &mut self,
        command: &str,
        depth: usize,
        dialect: ShellDialect,
        output_consumer: Option<Consumer>,
    ) -> Result<Option<LaunchVerdict>, ShellParseError> {
        if depth > MAX_DEPTH {
            return Ok(Some(LaunchVerdict::LaunchDepth));
        }
        let (prepared, expansions) = prepare(command, depth, false)?;
        for body in &expansions {
            if let Some(verdict) = self.blocked(body, depth + 1, dialect, None) {
                return Ok(Some(verdict));
            }
        }
        let scan = scan_shell_command(&prepared, dialect)?;
        let text = ShellText::new(&prepared);
        let tokens = &scan.tokens;
        let shell = reader(Consumer::Shell, dialect);
        let python = reader(Consumer::Python, dialect);
        let mut inspected = 0usize;
        let mut persistent_shell = false;
        let mut persistent_python = false;
        let mut functions = Functions::default();
        let mut shell_pipes = PipeConsumers::from_definitions(pipeline_definition_pipes(tokens));
        let mut python_pipes = shell_pipes.clone();
        let mut heredoc_index = 0;
        let mut leading = LeadingLiteralBindings::default();
        let mut start = 0;
        for end in 0..=tokens.len() {
            if end < tokens.len() && !separator(&tokens[end]) {
                continue;
            }
            let segment = &tokens[start..end];
            let incoming: &[ShellToken] = if start > 0 && tokens[start - 1].value == "|" {
                let mut begin = start - 1;
                while begin > 0 && !separator(&tokens[begin - 1]) {
                    begin -= 1;
                }
                &tokens[begin..start - 1]
            } else {
                &[]
            };
            let raw_words = executable_words(segment);
            let Some(words) = shell.words(segment) else {
                return Ok(Some(LaunchVerdict::LaunchDepth));
            };
            while scan
                .heredocs
                .get(heredoc_index)
                .is_some_and(|body| body.opener < start)
            {
                heredoc_index += 1;
            }
            let first_body = heredoc_index;
            while scan
                .heredocs
                .get(heredoc_index)
                .is_some_and(|body| body.opener < end)
            {
                heredoc_index += 1;
            }
            let bodies = &scan.heredocs[first_body..heredoc_index];
            let raw_parts = raw_executable_words(&text, segment, &scan.spans[start..end]);
            let bindings = leading.segment(
                &raw_words,
                &raw_parts,
                start
                    .checked_sub(1)
                    .map(|before| tokens[before].value.as_str()),
                tokens.get(end).map(|after| after.value.as_str()),
            );
            start = end + 1;
            if words.is_empty() {
                if raw_words.iter().take(2).any(|word| word == "exec") {
                    persistent_shell |= process_output_consumed(
                        segment,
                        &words,
                        &expansions,
                        depth,
                        shell,
                        &mut Functions::default(),
                    )?;
                    persistent_python |= process_output_consumed(
                        segment,
                        &words,
                        &expansions,
                        depth,
                        python,
                        &mut Functions::default(),
                    )?;
                }
                continue;
            }
            let bound = EXPANSION_REFERENCE
                .captures(&words[0])
                .and_then(|reference| {
                    let variable = reference.get(1).or_else(|| reference.get(2))?;
                    bindings.get(variable.as_str())
                })
                .filter(|value| !value.is_empty());
            let name = basename(bound.unwrap_or(&words[0])).to_owned();
            // A named shell decodes the script it runs in its own dialect.
            let inner = if name == "zsh" {
                ShellDialect::Zsh
            } else {
                ShellDialect::Bash
            };
            let piped = output_consumer == Some(Consumer::Shell)
                || persistent_shell
                || piped_to(
                    tokens,
                    end,
                    &expansions,
                    depth,
                    shell,
                    &mut functions,
                    &mut shell_pipes,
                )?
                || process_output_consumed(
                    segment,
                    &words,
                    &expansions,
                    depth,
                    shell,
                    &mut functions,
                )?;
            let python_piped = output_consumer == Some(Consumer::Python)
                || persistent_python
                || piped_to(
                    tokens,
                    end,
                    &expansions,
                    depth,
                    python,
                    &mut functions,
                    &mut python_pipes,
                )?
                || process_output_consumed(
                    segment,
                    &words,
                    &expansions,
                    depth,
                    python,
                    &mut functions,
                )?;
            let producer_consumer = output_consumer.or(if piped {
                Some(Consumer::Shell)
            } else if python_piped {
                Some(Consumer::Python)
            } else {
                None
            });
            if name.ends_with("()") {
                for word in &words[1..] {
                    if let Some(body) = indexed(&GROUP_MARKER, word, &expansions) {
                        for header in &words {
                            if let Some(function) = header.strip_suffix("()") {
                                functions.define(function, body);
                            }
                        }
                    }
                }
                continue;
            }
            let has_input_payload = !bodies.is_empty()
                || segment
                    .iter()
                    .any(|token| !token.quoted && here_string(&token.value));
            let shell_input =
                has_input_payload && consumes(segment, &expansions, depth, shell, &mut functions)?;
            let group_consumers: Vec<Consumer> = [
                piped.then_some(Consumer::Shell),
                python_piped.then_some(Consumer::Python),
            ]
            .into_iter()
            .flatten()
            .collect();
            let consumers: Vec<Option<Consumer>> = std::iter::once(None)
                .chain(group_consumers.iter().copied().map(Some))
                .collect();
            if let Some(definition) = functions.definition(&name).map(str::to_owned) {
                for &consumer in &consumers {
                    if let Some(verdict) = self.blocked(&definition, depth + 1, dialect, consumer) {
                        return Ok(Some(verdict));
                    }
                }
            }
            let stage = Stage {
                segment,
                words: &words,
                raw_words: &raw_words,
                raw_parts: &raw_parts,
                incoming,
                bodies,
                expansions: &expansions,
                depth,
                dialect,
            };
            for token in segment {
                if let Some(body) = indexed(&GROUP_MARKER, &token.value, &expansions) {
                    for &consumer in &group_consumers {
                        if let Some(verdict) =
                            self.blocked(body, depth + 1, dialect, Some(consumer))
                        {
                            return Ok(Some(verdict));
                        }
                    }
                }
                let Some(body) = indexed(&PROCESS_INPUT_MARKER, &token.value, &expansions) else {
                    continue;
                };
                let consumer = process_input_consumer(
                    &stage,
                    &token.value,
                    producer_consumer,
                    &mut functions,
                )?;
                if let Some(consumer) = consumer
                    && let Some(verdict) = self.blocked(body, depth + 1, dialect, Some(consumer))
                {
                    return Ok(Some(verdict));
                }
            }
            if PROVIDERS.contains(&name.as_str()) && !administration(&words[1..], &name) {
                return Ok(Some(LaunchVerdict::DirectLaunch));
            }
            if matches!(name.as_str(), "sed" | "gsed")
                && let Some(verdict) = self.sed(&stage, &bindings)?
            {
                return Ok(Some(verdict));
            }
            // Budget executable words; code operands and heredoc payloads belong
            // to their consumers, whose process operands are checked recursively.
            // The budget counts the words before any short-loop prefix is stripped,
            // so a long `repeat` count or loop name list stays inside the bound.
            let program = python_program(&words);
            let code_length = program
                .code
                .as_deref()
                .map_or(0, |code| code.chars().count());
            inspected += unwrapped_words(segment)
                .iter()
                .map(|word| word.chars().count())
                .sum::<usize>()
                .saturating_sub(code_length);
            if let Some(code) = &program.code
                && let Some(verdict) =
                    self.python_launch(code, depth + 1, dialect, PythonSite::Inline)
            {
                return Ok(Some(verdict));
            }
            if program.stdin {
                for body in bodies {
                    if let Some(verdict) =
                        self.python_launch(&body.text, depth + 1, dialect, PythonSite::Fed)
                    {
                        return Ok(Some(verdict));
                    }
                }
            }
            if cat_stdin(&words) {
                for (index, token) in segment.iter().enumerate().skip(1) {
                    let redirect = &segment[index - 1];
                    if redirect.quoted || !matches!(redirect.value.as_str(), "<<<" | "0<<<") {
                        continue;
                    }
                    if piped
                        && let Some(verdict) = self.blocked(&token.value, depth + 1, dialect, None)
                    {
                        return Ok(Some(verdict));
                    }
                    if python_piped
                        && let Some(verdict) =
                            self.python_launch(&token.value, depth + 1, dialect, PythonSite::Fed)
                    {
                        return Ok(Some(verdict));
                    }
                }
            }
            // Python reads, in order: here-strings into a stdin Python, then the words an
            // echo or printf pipes to one, then the heredoc bodies piped to one.
            let mut fed = Vec::new();
            if program.stdin {
                fed.extend(here_strings(segment));
            }
            if python_piped {
                if matches!(name.as_str(), "echo" | "printf") {
                    fed.extend(words[1..].iter().map(String::as_str));
                }
                fed.extend(bodies.iter().map(|body| body.text.as_str()));
            }
            for source in fed {
                if let Some(verdict) =
                    self.python_launch(source, depth + 1, dialect, PythonSite::Fed)
                {
                    return Ok(Some(verdict));
                }
            }
            if piped && matches!(name.as_str(), "echo" | "printf") {
                let mut values = words[1..].to_vec();
                if name == "echo" {
                    values.push(words[1..].join(" "));
                }
                // A delimiter printed by one command is only a fragment of the
                // downstream script; it does not itself launch an executable.
                for value in values {
                    if !matches!(py_strip(&value), "{" | "}")
                        && let Some(verdict) =
                            self.blocked(&value, depth + 1, dialect, output_consumer)
                    {
                        return Ok(Some(verdict));
                    }
                }
            }
            if SHELLS.contains(&name.as_str())
                && let Some(script) = c_script(&words)
            {
                for &consumer in &consumers {
                    if let Some(verdict) = self.blocked(script, depth + 1, inner, consumer) {
                        return Ok(Some(verdict));
                    }
                }
            }
            // Literal here-strings can feed shells inside a group or a -c script.
            if shell_input {
                for (index, token) in segment.iter().enumerate().skip(1) {
                    let redirect = &segment[index - 1];
                    if redirect.quoted
                        || !here_string(&redirect.value)
                        || !stdin_redirect(&redirect.value, segment)
                    {
                        continue;
                    }
                    for &consumer in &consumers {
                        if let Some(verdict) =
                            self.blocked(&token.value, depth + 1, inner, consumer)
                        {
                            return Ok(Some(verdict));
                        }
                    }
                }
            }
            if shell_input || piped {
                let body_dialect = if shell_input { inner } else { dialect };
                for body in bodies {
                    for &consumer in &consumers {
                        if let Some(verdict) =
                            self.blocked(&body.text, depth + 1, body_dialect, consumer)
                        {
                            return Ok(Some(verdict));
                        }
                    }
                }
            }
            for body in bodies.iter().filter(|body| !body.quoted) {
                let (_, substitutions) = prepare(&body.text, depth, true)?;
                for value in &substitutions {
                    if let Some(verdict) = self.blocked(value, depth + 1, dialect, None) {
                        return Ok(Some(verdict));
                    }
                }
            }
        }
        Ok((inspected > MAX_LENGTH).then_some(LaunchVerdict::InspectedLength))
    }

    /// The sed checks of `_evaluate_blocked`: program files and unread programs are opaque,
    /// `e` bodies are checked as shell code, and an execution that reads the pattern space
    /// needs known input.
    fn sed(
        &mut self,
        stage: &Stage<'_>,
        bindings: &BTreeMap<String, String>,
    ) -> Result<Option<LaunchVerdict>, ShellParseError> {
        let Stage {
            segment,
            words,
            raw_words,
            raw_parts,
            incoming,
            bodies,
            expansions,
            depth,
            dialect,
        } = *stage;
        let opaque = Ok(Some(LaunchVerdict::OpaqueShell));
        // Keep source quote provenance after literal wrappers are removed: it tells a
        // literal '$' in sed data from a dynamic program.
        let raw = raw_words
            .len()
            .checked_sub(words.len())
            .filter(|&prefix| raw_words[prefix..] == *words)
            .map(|prefix| raw_parts.get(prefix..).unwrap_or_default());
        let operands = sed_file_operands(words, raw, bindings, false);
        // Program files are unread executable input, even for a literal path.
        if operands.unresolved
            || !operands.script_files.is_empty()
            || operands
                .programs
                .iter()
                .any(|program| OPAQUE_MARKER.is_match(program))
        {
            return opaque;
        }
        let executions: Vec<_> = operands
            .programs
            .iter()
            .map(|program| sed_execution(program))
            .collect();
        for script in executions.iter().flat_map(|execution| &execution.commands) {
            if let Some(verdict) = self.sed_launch(script, depth + 1, dialect)? {
                return Ok(Some(verdict));
            }
        }
        let pattern_modified = executions
            .iter()
            .any(|execution| execution.pattern_modified);
        if executions
            .iter()
            .any(|execution| execution.unknown_execution)
        {
            return opaque;
        }
        if executions.iter().any(|execution| execution.substitutes)
            && (pattern_modified
                || words[1..].iter().any(|word| {
                    word == "--null-data"
                        || (word.starts_with('-') && !word.starts_with("--") && word.contains('z'))
                }))
        {
            return opaque;
        }
        if executions.iter().any(|execution| execution.reads_pattern) {
            let payloads: Vec<&str> = bodies.iter().map(|body| body.text.as_str()).collect();
            if pattern_modified
                || operands.inputs.iter().any(|path| path != "-")
                || !sed_known_input(segment, expansions, incoming, &payloads, depth)?
            {
                return opaque;
            }
        }
        Ok(None)
    }

    /// `_sed_launch`: a sed `e` body is shell code, and an unresolved executable name in
    /// it fails closed.
    fn sed_launch(
        &mut self,
        script: &str,
        depth: usize,
        dialect: ShellDialect,
    ) -> Result<Option<LaunchVerdict>, ShellParseError> {
        if let Some(verdict) = self.blocked(script, depth, dialect, None) {
            return Ok(Some(verdict));
        }
        let (prepared, expansions) = prepare(script, depth, false)?;
        for body in &expansions {
            if let Some(verdict) = self.sed_launch(body, depth + 1, dialect)? {
                return Ok(Some(verdict));
            }
        }
        let scan = scan_shell_command(&prepared, dialect)?;
        let text = ShellText::new(&prepared);
        let mut start = 0;
        for end in 0..=scan.tokens.len() {
            if end < scan.tokens.len() && !separator(&scan.tokens[end]) {
                continue;
            }
            let segment = &scan.tokens[start..end];
            let raw_words = executable_words(segment);
            let words = unwrapped_words(segment);
            if let Some(first) = words.first() {
                let raw_parts = raw_executable_words(&text, segment, &scan.spans[start..end]);
                let literal = raw_words
                    .len()
                    .checked_sub(words.len())
                    .is_some_and(|prefix| {
                        raw_words[prefix..] == *words
                            && raw_parts
                                .get(prefix)
                                .is_some_and(|raw| raw_shell_word_is_literal(raw))
                    });
                if (!literal && contains_unexpanded_shell_reference(first))
                    || OPAQUE_MARKER.is_match(first)
                {
                    return Ok(Some(LaunchVerdict::OpaqueShell));
                }
            }
            start = end + 1;
        }
        Ok(None)
    }

    /// `_python_launch`: the process calls of an inline Python program, each checked as the
    /// shell command it runs. Ambiguous imports cannot name a call and refuse.
    fn python_launch(
        &mut self,
        script: &str,
        depth: usize,
        dialect: ShellDialect,
        site: PythonSite,
    ) -> Option<LaunchVerdict> {
        let module = match (self.parse)(script) {
            Ok(module) => module,
            // Fed text keeps Python's reading: a syntax error is not a program it runs.
            Err(PythonSourceError::Syntax { .. } | PythonSourceError::UnsupportedSyntax { .. })
                if site == PythonSite::Fed =>
            {
                return None;
            }
            Err(error) => return Some(LaunchVerdict::Python(error)),
        };
        let Some(commands) = process_commands(&module) else {
            return Some(LaunchVerdict::OpaqueShell);
        };
        commands
            .iter()
            .find_map(|command| self.blocked(command, depth + 1, dialect, None))
    }
}

/// `_process_input_consumer`: what reads an input substitution used as stdin or as the
/// first script operand.
fn process_input_consumer(
    stage: &Stage<'_>,
    marker: &str,
    output_consumer: Option<Consumer>,
    functions: &mut Functions,
) -> Result<Option<Consumer>, ShellParseError> {
    let Stage {
        segment,
        words,
        expansions,
        depth,
        dialect,
        ..
    } = *stage;
    if let Some(index) = words.iter().position(|word| word == marker) {
        if basename(&words[0]) == "cat" && output_consumer.is_some() {
            return Ok(output_consumer);
        }
        let prefix = &words[..index];
        let through_operand = &words[..=index];
        if let [only] = prefix
            && matches!(basename(only), "source" | ".")
        {
            return Ok(Some(Consumer::Shell));
        }
        if shell_stdin(prefix) && !shell_stdin(through_operand) {
            return Ok(Some(Consumer::Shell));
        }
        if python_program(prefix).stdin && !python_program(through_operand).stdin {
            return Ok(Some(Consumer::Python));
        }
    }
    for (index, token) in segment.iter().enumerate().skip(1) {
        let redirect = &segment[index - 1];
        if token.value != marker || redirect.quoted || !stdin_redirect(&redirect.value, segment) {
            continue;
        }
        if cat_stdin(words) && output_consumer.is_some() {
            return Ok(output_consumer);
        }
        if consumes(
            segment,
            expansions,
            depth,
            reader(Consumer::Shell, dialect),
            functions,
        )? {
            return Ok(Some(Consumer::Shell));
        }
        if python_program(words).stdin {
            return Ok(Some(Consumer::Python));
        }
    }
    Ok(None)
}

/// `_stdin_redirect`: whether an input redirect reaches stdin, through literal descriptor
/// aliases in the segment.
fn stdin_redirect(value: &str, segment: &[ShellToken]) -> bool {
    let Some(redirect) = INPUT_REDIRECT.captures(value) else {
        return false;
    };
    let wanted = descriptor(redirect.get(1).map_or("", |found| found.as_str()));
    let mut reachable = vec!["0"];
    for token in segment.iter().filter(|token| !token.quoted) {
        if let Some(alias) = FD_ALIAS.captures(&token.value)
            && reachable.contains(&descriptor(alias.get(1).map_or("", |found| found.as_str())))
            && let Some(target) = alias.get(2)
        {
            reachable.push(target.as_str());
        }
    }
    reachable.contains(&wanted)
}

fn descriptor(digits: &str) -> &str {
    if digits.is_empty() { "0" } else { digits }
}

fn here_string(value: &str) -> bool {
    value.trim_start_matches(|ch: char| ch.is_ascii_digit()) == "<<<"
}

/// The words each unquoted here-string feeds.
fn here_strings(segment: &[ShellToken]) -> impl Iterator<Item = &str> {
    segment
        .windows(2)
        .filter(|pair| !pair[0].quoted && here_string(&pair[0].value))
        .map(|pair| pair[1].value.as_str())
}

/// `_cat_stdin`: `cat` reading its stdin.
fn cat_stdin(words: &[String]) -> bool {
    words.first().is_some_and(|first| basename(first) == "cat")
        && (words[1..].iter().any(|word| word == "-")
            || words[1..].iter().all(|word| word.starts_with('-')))
}

/// The `-c` script a shell runs: the word after the first option holding `c`, past `--`.
fn c_script(words: &[String]) -> Option<&str> {
    let index = words
        .iter()
        .skip(1)
        .position(|arg| arg.starts_with('-') && !arg.starts_with("--") && arg.contains('c'))?
        + 1;
    let mut script = &words[index + 1..words.len().min(index + 3)];
    if script.first().is_some_and(|word| word == "--") {
        script = &script[1..];
    }
    script.first().map(String::as_str)
}

/// `_literal_producer`: a lone `echo` or `printf` of literal words.
fn literal_producer(tokens: &[ShellToken]) -> bool {
    let words = unwrapped_words(tokens);
    words
        .first()
        .is_some_and(|first| matches!(basename(first), "echo" | "printf"))
        && !tokens.iter().any(separator)
        && words
            .iter()
            .all(|word| !word.contains('$') && !word.contains("__gobby_"))
}

/// `_sed_known_input`: whether sed reads only literal text.
fn sed_known_input(
    segment: &[ShellToken],
    expansions: &[String],
    incoming: &[ShellToken],
    payloads: &[&str],
    depth: usize,
) -> Result<bool, ShellParseError> {
    if !payloads.is_empty() && payloads.iter().all(|body| !body.contains('$')) {
        return Ok(true);
    }
    for pair in segment.windows(2) {
        let (redirect, value) = (&pair[0], &pair[1].value);
        if redirect.quoted || !stdin_redirect(&redirect.value, segment) {
            continue;
        }
        if here_string(&redirect.value) && !value.contains('$') {
            return Ok(true);
        }
        if let Some(body) = indexed(&PROCESS_INPUT_MARKER, value, expansions) {
            let (prepared, _) = prepare(body, depth + 1, false)?;
            if literal_producer(&scan_shell_command(&prepared, ShellDialect::Bash)?.tokens) {
                return Ok(true);
            }
        }
    }
    Ok(literal_producer(incoming))
}

/// `_raw_executable_words`: the segment's executable words as their source text.
fn raw_executable_words(
    text: &ShellText<'_>,
    segment: &[ShellToken],
    spans: &[(usize, usize)],
) -> Vec<String> {
    let raw: Vec<ShellToken> = segment
        .iter()
        .zip(spans)
        .map(|(token, &(left, right))| ShellToken {
            value: text.slice(left, right).to_owned(),
            quoted: token.quoted,
        })
        .collect();
    executable_words(&raw)
}
