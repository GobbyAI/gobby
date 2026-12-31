//! Shell-command matching for block-effect `command_pattern` selectors, as
//! `src/gobby/workflows/engine/command_matching.py` reads a command.
//!
//! A command is matched one executable segment at a time (see [`subjects`]). Quoted `;`,
//! `&`, `|`, `(` and backticks in a subject are not command boundaries, so they are blanked
//! before the pattern runs. `command_not_pattern` exempts over the unblanked executable
//! text, because an exemption can be established by an earlier segment and a quoted path
//! must still exempt under `mask_quoted`. A literal execution wrapper (`bash -c`, `eval`,
//! `xargs`, `watch`, `ssh`, `uv run`) runs a further command string, which is resolved
//! through the same rules to a bounded depth. Past that bound, or when a subject cannot be
//! read safely, the selector fails closed and matches.

pub(crate) mod approval;
pub(crate) mod environment;
mod fed;
pub(crate) mod heredoc;
#[cfg(feature = "test-support")]
pub mod probes;
pub(crate) mod subjects;
pub(crate) mod uv;
pub(crate) mod variables;

use std::sync::LazyLock;

use regex::Regex;

use self::subjects::{LanguageBodies, executable_command_subjects, pipeline_stages, stage_words};
use self::uv::{after_options, uv_run_argvs};
use self::variables::{Names, expand_stage};
use super::ansi_c::opens_ansi_c_quote;
use super::commands::shell_command_name;
use super::cwd::SHELL_WRAPPER_DEPTH;
use super::execution::{SHELLS, shell_execution};
use super::launch::{
    PipeConsumers, Reading, piped_to_shell, pipeline_definition_pipes, python_name, python_program,
    shell_stdin,
};
use super::shell::{ShellDialect, ShellParseError, ShellScan};
use super::words::{UnwrapOptions, possible_rtk_git, shlex_join, unwrap};
use crate::matching::patterns::{CompiledPattern, PatternRuntimeError};

/// The scanner as this module and [`subjects`] call it (`command_matching.scan_shell_command`),
/// which the conformance probe meters.
fn scan_shell_command(command: &str, dialect: ShellDialect) -> Result<ShellScan, ShellParseError> {
    #[cfg(feature = "test-support")]
    probes::SCANNED.set(probes::SCANNED.get() + command.chars().count());
    super::shell::scan_shell_command(command, dialect)
}

const SHELL_DIALECTS: [ShellDialect; 2] = [ShellDialect::Bash, ShellDialect::Zsh];
/// The lookbehind class bundled command-position patterns use, minus newline.
const QUOTED_COMMAND_BOUNDARIES: &[char] = &[';', '|', '&', '(', '`'];
/// procps watch: only these take a separate operand; -d/-p/-x and the rest are flags.
const WATCH_VALUE_OPTIONS: &[&str] = &["-n", "--interval", "-q", "--equexit"];
const SSH_VALUE_OPTIONS: &[&str] = &[
    "-p", "-l", "-i", "-o", "-F", "-c", "-m", "-b", "-e", "-D", "-L", "-R", "-W", "-J", "-S", "-w",
    "-B", "-I", "-Q", "-E", "-O", "-P",
];
const SEQUENCING_OR_PIPE: [&str; 6] = ["|", "&&", "||", ";", "&", "\n"];

pub(crate) static SU_COMMAND_OPTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A-[flmpP]*c(.*)\z").expect("su command option pattern"));
pub(crate) static ECHO_FLAGS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A-[neE]+\z").expect("echo flag pattern"));

/// A pattern search, injectable so the fail-closed paths can be exercised.
pub type PatternSearch = fn(&CompiledPattern, &str) -> Result<bool, PatternRuntimeError>;

/// The patterns of one block effect's command selector.
#[derive(Clone, Copy, Debug)]
pub struct CommandPatterns<'a> {
    /// `command_pattern`; without one the selector is unconstrained and matches.
    pub pattern: Option<&'a CompiledPattern>,
    /// `command_not_pattern`, searched over the unmasked executable text.
    pub not_pattern: Option<&'a CompiledPattern>,
    /// Blank all quoted string data, not only quoted command boundaries.
    pub mask_quoted: bool,
    /// Resolve the argv `uv run`, `uv tool run` and `uvx` execute.
    pub resolve_uv_run: bool,
}

/// How a command meets a selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandSelection {
    /// No subject matches `command_pattern`.
    Unmatched,
    /// The selector matches.
    Selected,
    /// A subject matches, and `command_not_pattern` exempts the command.
    Exempted,
}

impl CommandSelection {
    /// Python's `command_patterns_match` result.
    pub fn selects(self) -> bool {
        self == Self::Selected
    }
}

/// How `command` meets these patterns, searching with [`CompiledPattern::search`].
///
/// An `Err` is a pattern that could not be searched. The caller fails closed: it blocks and
/// never exempts.
pub fn command_patterns_match(
    command: &str,
    patterns: &CommandPatterns<'_>,
) -> Result<CommandSelection, PatternRuntimeError> {
    command_patterns_match_with(command, patterns, CompiledPattern::search)
}

/// [`command_patterns_match`] with the pattern search supplied.
pub fn command_patterns_match_with(
    command: &str,
    patterns: &CommandPatterns<'_>,
    search: PatternSearch,
) -> Result<CommandSelection, PatternRuntimeError> {
    let Some(pattern) = patterns.pattern else {
        return Ok(CommandSelection::Selected);
    };
    let Some((pattern_subjects, exemption_text)) =
        selector_subjects(command, patterns.mask_quoted, patterns.resolve_uv_run)
    else {
        // Code nested past the wrapper bound is unread, so the selector fails closed.
        return Ok(CommandSelection::Selected);
    };
    let mut matched = false;
    for subject in &pattern_subjects {
        if search(pattern, subject)? {
            matched = true;
            break;
        }
    }
    if !matched {
        return Ok(CommandSelection::Unmatched);
    }
    match patterns.not_pattern {
        Some(not_pattern) if search(not_pattern, &exemption_text)? => {
            Ok(CommandSelection::Exempted)
        }
        _ => Ok(CommandSelection::Selected),
    }
}

/// The pattern subjects and exemption text of `command` (`_selector_subjects`), or `None`
/// when a wrapper nests past the bound or a subject cannot be read safely.
pub(crate) fn selector_subjects(
    command: &str,
    mask_quoted: bool,
    resolve_uv_run: bool,
) -> Option<(Vec<String>, String)> {
    let subjects = executable_command_subjects(command, LanguageBodies::Subjects);
    let exemption_text = subjects.join("\n");
    let mask: fn(&str) -> String = if mask_quoted {
        mask_quoted_spans
    } else {
        mask_quoted_command_boundaries
    };
    let mut pattern_subjects = Vec::new();
    let collector = Collector {
        mask,
        resolve_uv_run,
    };
    collector
        .collect(
            command,
            &subjects,
            Names::initial(),
            0,
            &mut pattern_subjects,
        )
        .ok()
        .filter(|&complete| complete)
        .map(|_| (pattern_subjects, exemption_text))
}

struct Collector {
    mask: fn(&str) -> String,
    resolve_uv_run: bool,
}

impl Collector {
    /// Append the match texts of `subjects`, the executable subjects of `level`, in command
    /// order (`_collect_subjects`). Each subject runs after the ones before it, so the
    /// assignments they make reach later subjects. `Ok(false)` is a subject that cannot be
    /// read safely or a wrapper past the bound.
    ///
    /// A stdin-fed shell whose producer and consumer land in different subjects (`|& sh`,
    /// `| if …; then sh; fi`) is read once over the whole `level` after its subjects.
    fn collect(
        &self,
        level: &str,
        subjects: &[String],
        mut names: Names,
        depth: usize,
        out: &mut Vec<String>,
    ) -> Result<bool, ShellParseError> {
        let mut emitted = Vec::new();
        for text in subjects {
            if text.contains('`') && scan_shell_command(text, ShellDialect::Bash).is_err() {
                // An unresolved backquote body cannot safely exclude a selector.
                return Ok(false);
            }
            out.push((self.mask)(text));
            // Quotes and backslashes inside a word vanish before it runs, so match each
            // stage's decoded words too, re-quoted so a word holding spaces stays data.
            let stages;
            (stages, names) = decoded_stages(text, &names);
            out.extend(stages.iter().map(|words| (self.mask)(&shlex_join(words))));
            let mut scripts = wrapper_scripts(&stages, self.resolve_uv_run);
            scripts.extend(shell_input_scripts(text, Reading::Native)?);
            if !self.run_scripts(scripts, &names, depth, out, &mut emitted)? {
                return Ok(false);
            }
        }
        let unread = fed::native_scripts(level)?
            .into_iter()
            .filter(|script| !emitted.contains(script))
            .collect();
        self.run_scripts(unread, &names, depth, out, &mut emitted)
    }

    /// Collect each script a subject runs, as a nested level.
    fn run_scripts(
        &self,
        scripts: Vec<String>,
        names: &Names,
        depth: usize,
        out: &mut Vec<String>,
        emitted: &mut Vec<String>,
    ) -> Result<bool, ShellParseError> {
        if !scripts.is_empty() && depth >= SHELL_WRAPPER_DEPTH {
            return Ok(false);
        }
        for script in scripts {
            let level = format!("{}{script}", names.assignment_prefix());
            emitted.push(script);
            let inner = executable_command_subjects(&level, LanguageBodies::Subjects);
            if !self.collect(&level, &inner, names.clone(), depth + 1, out)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Each pipeline stage's words as bash and as zsh would run them (`_decoded_stages`), and
/// the names the subject leaves set.
fn decoded_stages(subject: &str, names: &Names) -> (Vec<Vec<String>>, Names) {
    let mut stages: Vec<Vec<String>> = Vec::new();
    let mut carried = names.clone();
    for dialect in SHELL_DIALECTS {
        let Ok(scan) = scan_shell_command(subject, dialect) else {
            continue;
        };
        let mut dialect_names = names.clone();
        for stage in pipeline_stages(&scan.tokens) {
            let mut words = stage_words(stage.iter().map(|&index| &scan.tokens[index]));
            // A subshell runs its body: `(time cmd)` scans as `(time`, `cmd)`.
            if words.first().is_some_and(|word| word.starts_with('(')) {
                let head = words[0].trim_start_matches('(').to_owned();
                if head.is_empty() {
                    words.remove(0);
                } else {
                    words[0] = head;
                }
                if let Some(last) = words.last() {
                    let tail = last.trim_end_matches(')').to_owned();
                    if tail.is_empty() {
                        words.pop();
                    } else {
                        *words.last_mut().expect("a last word") = tail;
                    }
                }
            }
            let words = expand_stage(&words, &mut dialect_names);
            if !words.is_empty() && !stages.contains(&words) {
                stages.push(words);
            }
        }
        carried.update(&dialect_names);
    }
    (stages, carried)
}

/// The command strings a segment's literal wrappers would execute (`_wrapper_scripts`).
/// Only arguments that are code count; a data argument to an ordinary command is not a
/// wrapper and yields nothing.
pub(crate) fn wrapper_scripts(stages: &[Vec<String>], resolve_uv_run: bool) -> Vec<String> {
    let mut scripts = Vec::new();
    for words in stages {
        let unwrapped = unwrap(words, UnwrapOptions::default()).words;
        let Some(first) = unwrapped.first() else {
            continue;
        };
        let name = shell_command_name(first);
        if let Some(git) = possible_rtk_git(&unwrapped) {
            scripts.push(shlex_join(git));
        }
        if name == "find" {
            find_scripts(&unwrapped, &mut scripts);
            continue;
        }
        if python_name(name) {
            let module_args = python_program(&unwrapped).module_args;
            // `gobby.cli` is the runnable module; `gobby` names the same CLI.
            if matches!(
                module_args.first().map(String::as_str),
                Some("gobby" | "gobby.cli")
            ) {
                let mut argv = vec!["gobby".to_owned()];
                argv.extend(module_args[1..].iter().cloned());
                scripts.push(shlex_join(&argv));
            }
        }
        if name == "su" {
            su_script(&unwrapped, &mut scripts);
        }
        if SHELLS.contains(&name) {
            if let Some(command) =
                shell_execution(&unwrapped, false, false).and_then(|execution| execution.command)
            {
                scripts.push(command);
            }
            continue;
        }
        // watch and ssh join every remaining word into the command they run.
        if name == "watch" {
            let rest = after_options(&unwrapped[1..], WATCH_VALUE_OPTIONS, true);
            if !rest.is_empty() {
                scripts.push(rest.join(" "));
            }
            continue;
        }
        if name == "ssh" {
            let rest = after_options(&unwrapped[1..], SSH_VALUE_OPTIONS, false);
            if rest.len() > 1 {
                scripts.push(rest[1..].join(" "));
            }
            continue;
        }
        // These exec their argv directly, so each word stays one word.
        if let Some(argvs) = uv_run_argvs(name, &unwrapped[1..]) {
            if resolve_uv_run {
                scripts.extend(
                    argvs
                        .iter()
                        .filter(|argv| !argv.is_empty())
                        .map(|argv| shlex_join(argv)),
                );
            }
            continue;
        }
        if unwrapped != *words {
            scripts.push(shlex_join(&unwrapped));
        }
    }
    scripts
}

/// `find -exec` and its kin run the words up to `;` or `+`.
fn find_scripts(unwrapped: &[String], scripts: &mut Vec<String>) {
    let mut next_expression = 0;
    for (index, word) in unwrapped.iter().enumerate() {
        if index >= next_expression
            && matches!(word.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir")
        {
            let end = (index + 1..unwrapped.len())
                .find(|&end| matches!(unwrapped[end].as_str(), ";" | "+"))
                .unwrap_or(unwrapped.len());
            if index + 1 < end {
                scripts.push(shlex_join(&unwrapped[index + 1..end]));
            }
            next_expression = end + 1;
        }
    }
}

/// The command `su -c`, `--command` or a clustered `-…c` runs.
fn su_script(unwrapped: &[String], scripts: &mut Vec<String>) {
    for (index, word) in unwrapped.iter().enumerate().skip(1) {
        if matches!(word.as_str(), "-c" | "--command") && index + 1 < unwrapped.len() {
            scripts.push(unwrapped[index + 1].clone());
            return;
        }
        if let Some(script) = word.strip_prefix("--command=") {
            scripts.push(script.to_owned());
            return;
        }
        if let Some(option) = SU_COMMAND_OPTION.captures(word) {
            let script = match &option[1] {
                "" => unwrapped.get(index + 1).cloned().unwrap_or_default(),
                attached => attached.to_owned(),
            };
            if !script.is_empty() {
                scripts.push(script);
            }
            return;
        }
    }
}

/// Literal stdin projected only when a shell will execute it (`_shell_input_scripts`).
///
/// The native reading adds, in each dialect that scans, the [`fed::native_scripts`] that
/// dialect's Python reading did not project.
pub(crate) fn shell_input_scripts(
    command: &str,
    reading: Reading,
) -> Result<Vec<String>, ShellParseError> {
    let mut all = Vec::new();
    let mut native: Option<Vec<String>> = None;
    for dialect in SHELL_DIALECTS {
        let Ok(scan) = scan_shell_command(command, dialect) else {
            continue;
        };
        let mut scripts = Vec::new();
        let tokens = &scan.tokens;
        let mut consumers = PipeConsumers::from_definitions(pipeline_definition_pipes(tokens));
        let mut start = 0;
        for end in 0..=tokens.len() {
            if end < tokens.len()
                && (tokens[end].quoted || !SEQUENCING_OR_PIPE.contains(&tokens[end].value.as_str()))
            {
                continue;
            }
            let stage = &tokens[start..end];
            let words = unwrap(&stage_words(stage), UnwrapOptions::default()).words;
            start = end + 1;
            let Some(first) = words.first() else {
                continue;
            };
            let name = shell_command_name(first);
            if matches!(name, "echo" | "printf") && piped_to_shell(tokens, end, &mut consumers)? {
                if name == "echo" {
                    let cursor = words[1..]
                        .iter()
                        .position(|word| !ECHO_FLAGS.is_match(word))
                        .map_or(words.len(), |offset| offset + 1);
                    scripts.push(words[cursor..].join(" "));
                } else {
                    scripts.extend(words[1..].iter().cloned());
                }
            }
            if shell_stdin(&words) {
                scripts.extend(fed::here_strings(stage));
            }
        }
        if reading == Reading::Native {
            let added = match &native {
                Some(added) => added,
                None => native.insert(fed::native_scripts(command)?),
            };
            for script in added {
                if !scripts.contains(script) {
                    scripts.push(script.clone());
                }
            }
        }
        all.append(&mut scripts);
    }
    Ok(all)
}

/// Blank shell string data so command patterns see only code (`mask_quoted_spans`).
///
/// Single-quoted spans are always data. A double-quoted span stays visible when it holds
/// an unescaped `$(` or backtick, because the substitution still executes. Quote characters
/// are kept; masked characters become spaces. An unquoted `#` starts a comment through the
/// newline, and a quote inside it is prose.
pub(crate) fn mask_quoted_spans(command: &str) -> String {
    blank_quoted_chars(command, None)
}

/// Blank `; & | (` and backticks inside quotes so lookbehinds miss them.
pub(crate) fn mask_quoted_command_boundaries(command: &str) -> String {
    blank_quoted_chars(command, Some(QUOTED_COMMAND_BOUNDARIES))
}

fn blank_quoted_chars(command: &str, only: Option<&[char]>) -> String {
    let chars: Vec<char> = command.chars().collect();
    let mut out = chars.clone();
    let length = chars.len();
    let blank = |range: std::ops::Range<usize>, out: &mut Vec<char>| {
        for index in range {
            if only.is_none_or(|set| set.contains(&chars[index])) {
                out[index] = ' ';
            }
        }
    };
    let mut index = 0;
    while index < length {
        let ch = chars[index];
        let Ok(ansi_c) = opens_ansi_c_quote(&chars, index) else {
            return command.to_owned();
        };
        if ch == '\\' {
            index += 2;
        } else if ch == '#' && (index == 0 || " \t\n;|&()".contains(chars[index - 1])) {
            // A comment's text is prose, so a quote there must not open a span.
            index = (index..length)
                .find(|&end| chars[end] == '\n')
                .unwrap_or(length);
        } else if ansi_c {
            // ANSI-C `$'...'`: a backslash escapes the next character.
            let mut end = index + 2;
            while end < length && chars[end] != '\'' {
                end += if chars[end] == '\\' { 2 } else { 1 };
            }
            let end = end.min(length);
            blank(index + 2..end, &mut out);
            index = end + 1;
        } else if ch == '\'' {
            let end = (index + 1..length)
                .find(|&end| chars[end] == '\'')
                .unwrap_or(length);
            blank(index + 1..end, &mut out);
            index = end + 1;
        } else if ch == '"' {
            let mut end = index + 1;
            let mut live = false;
            while end < length && chars[end] != '"' {
                // An escaped backtick or `$(` is literal, so only a bare one runs.
                live |=
                    chars[end] == '`' || (chars[end] == '$' && chars.get(end + 1) == Some(&'('));
                end = (end + if chars[end] == '\\' { 2 } else { 1 }).min(length);
            }
            if !live {
                blank(index + 1..end, &mut out);
            }
            index = end + 1;
        } else {
            index += 1;
        }
    }
    out.into_iter().collect()
}
