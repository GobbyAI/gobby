//! Command positions and data operands: where an expansion could choose what runs, and which
//! words are only data.

use std::collections::{HashMap, HashSet};

use super::git::{after_flags, alias_stage, configured_stage, global_option_words};
use super::git_subcommands::{runs_configured_command, word_expands};
use super::subjects::{Setup, Subject};
use super::words::{WordSyntax, basename_is, has_active, single_field, slot_hazard, word_syntax};
use super::{Guarded, MAX_DEPTH, Unreadable, unwrapped};
use crate::normalize::command_match::uv::uv_run_argvs;
use crate::normalize::launch::{basename, python_name, python_program, separator};
use crate::normalize::shell::{
    ShellScan, is_fd_duplication_token, is_shell_input_redirection_token,
    is_shell_output_redirection_token,
};
use crate::normalize::syntax::ShellText;
use crate::normalize::words::assignment;

type Span = (usize, usize);

const CLI: &str = "gobby";
const CLI_MODULE: &str = "gobby.cli";
/// Commands whose operands are data.
const DATA_HEADS: [&str; 13] = [
    "echo", "printf", "rg", "grep", "gcode", "cat", "ls", "wc", "cp", "cd", "curl", "test", "[",
];
/// Git subcommands whose operands are revisions or pathspecs.
const GIT_READ_ONLY: [&str; 12] = [
    "blame",
    "cat-file",
    "describe",
    "diff",
    "log",
    "ls-files",
    "ls-tree",
    "rev-list",
    "rev-parse",
    "show",
    "shortlog",
    "status",
];
/// The other Git subcommands an alias cannot replace.
const GIT_BUILTINS: [&str; 33] = [
    "add",
    "am",
    "apply",
    "archive",
    "bisect",
    "branch",
    "checkout",
    "cherry-pick",
    "clean",
    "clone",
    "commit",
    "config",
    "fetch",
    "gc",
    "grep",
    "init",
    "merge",
    "mv",
    "notes",
    "pull",
    "push",
    "rebase",
    "reflog",
    "remote",
    "reset",
    "restore",
    "revert",
    "rm",
    "stash",
    "submodule",
    "switch",
    "tag",
    "worktree",
];
const SUBMODULE_FLAGS: &[&str] = &["--recursive", "--quiet", "-q"];
const ASSIGNMENT_HEADS: [&str; 5] = ["export", "declare", "local", "readonly", "typeset"];
/// Reserved words that introduce a simple command, so the command word follows them.
const COMPOUND_PREFIXES: [&str; 9] = [
    "!", "{", "do", "else", "elif", "if", "then", "until", "while",
];

/// How env reads an option word (`_env_option`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum EnvOption {
    /// `-S`: the string builds the command line.
    Split,
    /// The next word is the option's value.
    Value,
    Flag,
}

/// getopt accepts any unambiguous long prefix (`--spl`, `--uns`). In a short cluster the
/// first value letter takes the rest, or the next word when it is last.
fn env_option(word: &str) -> EnvOption {
    if let Some(long) = word.strip_prefix("--") {
        let (name, attached) = long
            .split_once('=')
            .map_or((long, false), |(name, _)| (name, true));
        return if !name.is_empty() && "split-string".starts_with(name) {
            EnvOption::Split
        } else if !name.is_empty()
            && !attached
            && ("unset".starts_with(name) || "chdir".starts_with(name))
        {
            EnvOption::Value
        } else {
            EnvOption::Flag
        };
    }
    for (index, letter) in word.char_indices().skip(1) {
        if letter == 'S' {
            return EnvOption::Split;
        }
        if "uCP".contains(letter) {
            return if index + 1 == word.len() {
                EnvOption::Value
            } else {
                EnvOption::Flag
            };
        }
    }
    EnvOption::Flag
}

fn git_builtin(word: &str) -> bool {
    GIT_BUILTINS.contains(&word) || GIT_READ_ONLY.contains(&word)
}

fn is_cli(name: &str) -> bool {
    matches!(name, CLI | CLI_MODULE)
}

/// One stage's decoded words beside their source text.
#[derive(Default)]
struct Stage<'a> {
    words: Vec<String>,
    raw: Vec<&'a str>,
}

/// Whether an expansion sits where it could choose a command of the protected CLI
/// (`_command_slots`). `setup` is what the whole command sets up for this subject.
pub(super) fn command_slots(subject: &Subject, setup: Setup) -> Guarded<bool> {
    let text = ShellText::new(&subject.text);
    let mut stage = Stage::default();
    for (token, &(start, end)) in subject.scan.tokens.iter().zip(&subject.scan.spans) {
        if separator(token) {
            if std::mem::take(&mut stage).hazard(setup)? {
                return Ok(true);
            }
        } else {
            stage.words.push(token.value.clone());
            stage.raw.push(text.slice(start, end));
        }
    }
    stage.hazard(setup)
}

impl Stage<'_> {
    fn any_hazard(&self) -> Guarded<bool> {
        for raw in &self.raw {
            if slot_hazard(raw, true)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the two positional words after `index` hold a brace or an expansion, skipping
    /// literal flags and the `--config` value.
    fn positional_slots(&self, index: usize) -> Guarded<bool> {
        let mut cursor = index + 1;
        let mut slots = 0;
        while cursor < self.words.len() && slots < 2 {
            let word = &self.words[cursor];
            if slot_hazard(self.raw[cursor], !word.starts_with("--config="))? {
                return Ok(true);
            }
            if word == "--config" && slots == 0 {
                cursor += 1;
                if cursor < self.raw.len() && slot_hazard(self.raw[cursor], false)? {
                    return Ok(true);
                }
            } else if !word.starts_with('-') {
                slots += 1;
            }
            cursor += 1;
        }
        Ok(false)
    }

    /// Whether any word from `first` on that names the protected CLI has a hazard in its
    /// command slots.
    fn cli_slots(&self, first: usize) -> Guarded<bool> {
        for index in first..self.words.len() {
            let word = &self.words[index];
            let module = word == CLI_MODULE && index > 0 && self.words[index - 1] == "-m";
            if (basename(word) == CLI || module) && self.positional_slots(index)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The index in this stage of an argv that is the stage's own tail.
    fn tail_index(&self, argv: &[String]) -> Option<usize> {
        let index = self.words.len().checked_sub(argv.len())?;
        (argv[1..] == self.words[index + 1..]).then_some(index)
    }

    /// `_stage_slots`.
    fn hazard(&self, setup: Setup) -> Guarded<bool> {
        if alias_stage(&self.words) && self.any_hazard()? {
            return Ok(true);
        }
        if setup.git_configured && configured_stage(&self.words) {
            // A brace on its own opens a group and expands to nothing else.
            for raw in self.raw.iter().filter(|raw| **raw != "{") {
                if slot_hazard(raw, true)? {
                    return Ok(true);
                }
            }
        }
        // Shell setup can replace ordinary command heads with argv launchers.
        if setup.strict && self.cli_slots(0)? {
            return Ok(true);
        }
        let mut pending = vec![(self.words.clone(), 0)];
        while let Some((argv, depth)) = pending.pop() {
            if depth > MAX_DEPTH {
                return Err(Unreadable);
            }
            let mut argv = unwrapped(&argv);
            let Some(first) = argv.first() else {
                continue;
            };
            let mut name = basename(first).to_owned();
            let mut builtin = false;
            if name == "find" {
                // Its action operands run as an argv.
                for (index, word) in argv.iter().enumerate() {
                    if matches!(word.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir") {
                        pending.push((argv[index + 1..].to_vec(), depth + 1));
                    }
                }
            }
            if name == "git"
                && let Some(offset) = self.tail_index(&argv)
            {
                // A subcommand that is not built in runs what a config file defines for it.
                let expands = self.raw[offset..]
                    .iter()
                    .map(|raw| word_expands(raw))
                    .collect::<Guarded<Vec<_>>>()?;
                if runs_configured_command(&argv, &expands) {
                    return Ok(true);
                }
            }
            if name == "git"
                && let Some(offset) = self.tail_index(&argv)
                && let Some(cursor) = git_subcommand(&argv)
            {
                // An expanded subcommand can select an alias that runs its arguments.
                let hazard = slot_hazard(self.raw[offset + cursor], true)?;
                builtin = git_builtin(&argv[cursor]) && !hazard;
                if let Some(nested) = git_nested_argv(&argv[cursor..]) {
                    pending.push((nested.to_vec(), depth + 1));
                }
                if hazard && self.cli_slots(offset + cursor + 1)? {
                    return Ok(true);
                }
            }
            if let Some(nested) = uv_run_argvs(&name, &argv[1..]) {
                pending.extend(nested.into_iter().map(|argv| (argv, depth + 1)));
                continue;
            }
            if python_name(&name) {
                let module = python_program(&argv).module_args;
                match module.first() {
                    Some(program) if is_cli(program) => {
                        name.clone_from(program);
                        argv = module;
                    }
                    Some(_) => {
                        pending.push((module, depth + 1));
                        continue;
                    }
                    None => {}
                }
            }
            // An unknown head may run any later word. Only known operand grammars exclude
            // their arguments.
            let known = DATA_HEADS.contains(&name.as_str())
                || matches!(name.as_str(), "diff" | "find")
                || is_cli(&name)
                || python_name(&name)
                || builtin;
            if !known && self.cli_slots(0)? {
                return Ok(true);
            }
            let Some(index) = self.tail_index(&argv) else {
                // A split-string wrapper can build an argv with no source text of its own.
                if is_cli(&name) && self.any_hazard()? {
                    return Ok(true);
                }
                continue;
            };
            let raw = self.raw[index];
            if (basename_is(raw, CLI)? && slot_hazard(raw, true)?)
                || (is_cli(&name) && self.positional_slots(index)?)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// The index of a Git argv's subcommand, after its global options.
fn git_subcommand(argv: &[String]) -> Option<usize> {
    let mut cursor = 1;
    while let Some(count) = global_option_words(argv.get(cursor)?) {
        cursor += count;
    }
    Some(cursor)
}

/// The argv `bisect run` or `submodule foreach` executes; `words` starts at the subcommand.
fn git_nested_argv(words: &[String]) -> Option<&[String]> {
    let (subcommand, args) = words.split_first()?;
    let (action, flags): (&str, &[&str]) = match subcommand.as_str() {
        "bisect" => ("run", &[]),
        "submodule" => ("foreach", SUBMODULE_FLAGS),
        _ => return None,
    };
    let (word, nested) = after_flags(args, flags).split_first()?;
    (word == action).then(|| after_flags(nested, flags))
}

/// The token indices of each simple command's words, without redirections and their targets.
fn command_words(scan: &ShellScan) -> Vec<Vec<usize>> {
    let mut commands = vec![Vec::new()];
    let mut target = false;
    for (index, token) in scan.tokens.iter().enumerate() {
        if separator(token) {
            target = false;
            commands.push(Vec::new());
        } else if target {
            target = false;
        } else if is_fd_duplication_token(token) {
            continue;
        } else if is_shell_input_redirection_token(token)
            || is_shell_output_redirection_token(token)
        {
            target = true;
        } else if let Some(command) = commands.last_mut() {
            command.push(index);
        }
    }
    commands
}

/// The offset of an assignment word's value.
fn value_offset(raw: &str) -> Option<usize> {
    // The name and operator are ASCII, so bytes and code points agree.
    assignment(raw).map(|(_, value)| raw.len() - value.len())
}

/// The `--config` values of a literal protected CLI command, which are data
/// (`_config_operands`).
pub(super) fn config_operands(text: &ShellText<'_>, scan: &ShellScan) -> Guarded<HashSet<Span>> {
    let mut operands = HashSet::new();
    let raw = |index: usize| text.slice(scan.spans[index].0, scan.spans[index].1);
    for command in command_words(scan) {
        let mut words = command
            .into_iter()
            .skip_while(|&index| value_offset(raw(index)).is_some());
        let Some(head) = words.next() else {
            continue;
        };
        if scan.tokens[head].value != CLI || word_syntax(raw(head))? != WordSyntax::Literal {
            continue;
        }
        while let Some(index) = words.next() {
            let word = &scan.tokens[index].value;
            if word == "--config" {
                operands.extend(words.next().map(|value| scan.spans[value]));
            } else if word.starts_with("--config=") {
                operands.insert(scan.spans[index]);
            }
        }
    }
    Ok(operands)
}

/// The words known to be data, each with the offset of its value (`_data_operands`).
pub(super) fn data_operands(
    text: &ShellText<'_>,
    scan: &ShellScan,
) -> Guarded<HashMap<Span, usize>> {
    let mut operands = HashMap::new();
    for command in command_words(scan) {
        // The command word; empty when it is not literal.
        let mut head: Option<&str> = None;
        let mut git_read_only = None;
        let mut git_value = false;
        // env reads options and NAME=value operands until the command it runs.
        let (mut env_operands, mut env_value) = (false, false);
        for index in command {
            let token = &scan.tokens[index];
            let word = token.value.as_str();
            let span = scan.spans[index];
            let raw = text.slice(span.0, span.1);
            let assigns = head.is_none_or(|head| ASSIGNMENT_HEADS.contains(&head))
                || (env_operands && !env_value && single_field(raw));
            if assigns && let Some(offset) = value_offset(raw) {
                operands.insert(span, offset);
                continue;
            }
            if env_operands {
                if env_value {
                    // An option's value (a name, directory or search path) stays strict.
                    env_value = false;
                    continue;
                }
                let option = if raw.starts_with('-') {
                    env_option(word)
                } else {
                    EnvOption::Split
                };
                if option == EnvOption::Value {
                    env_value = true;
                    continue;
                }
                if option == EnvOption::Flag {
                    continue;
                }
                // The command env runs, a split string that builds one, or a value that splits.
                env_operands = false;
            }
            let Some(head) = head else {
                if token.quoted || !COMPOUND_PREFIXES.contains(&word) {
                    let literal =
                        word_syntax(raw)? == WordSyntax::Literal && !has_active(raw, "*?[")?;
                    head = Some(if literal { word } else { "" });
                    env_operands = literal && word == "env";
                }
                continue;
            };
            if head != "git" {
                if DATA_HEADS.contains(&head) {
                    operands.insert(span, 0);
                }
            } else if let Some(read_only) = git_read_only {
                if read_only && !raw.starts_with('-') {
                    operands.insert(span, 0);
                }
            } else if git_value {
                git_value = false;
            } else {
                match global_option_words(word) {
                    Some(count) => git_value = count == 2,
                    None => git_read_only = Some(GIT_READ_ONLY.contains(&word)),
                }
            }
        }
    }
    Ok(operands)
}
