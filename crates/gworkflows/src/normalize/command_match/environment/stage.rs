//! One pipeline stage of `_program` in `command_environment.py`, with the builtins and shell
//! options it reads.

use super::parameters::literal_arithmetic;
use super::{Check, Frame, Modes, Syntax};
use crate::normalize::command_match::subjects::stage_words;
use crate::normalize::command_match::uv::language_stage;
use crate::normalize::command_match::wrapper_scripts;
use crate::normalize::commands::{raw_shell_word_is_literal, shell_command_name};
use crate::normalize::execution::{SHELLS, shell_execution};
use crate::normalize::launch::python_program;
use crate::normalize::shell::{ShellDialect, ShellToken, kept_after_redirections};
use crate::normalize::words::{EnvironmentChange, UnwrapOptions, WrapperEffect, unwrap};

const CONTROL_WORDS: [&str; 9] = [
    "if", "then", "else", "elif", "for", "while", "until", "case", "{",
];
const INPUT_BUILTINS: [&str; 4] = ["read", "readarray", "mapfile", "getopts"];
const DECLARATIONS: [&str; 7] = [
    "export", "declare", "typeset", "local", "readonly", "integer", "float",
];

/// One pipeline stage: its tokens, each token's raw source text, and its segment's text.
pub(super) struct Stage<'a> {
    pub(super) tokens: &'a [&'a ShellToken],
    pub(super) raw_words: &'a [&'a str],
    pub(super) text: &'a str,
}

pub(super) enum Outcome {
    /// The stage may set the variable.
    Sets,
    /// The stage leaves the modes as they were (`continue` in Python).
    Skipped,
    /// The modes after the stage.
    Modes(Modes),
}

pub(in crate::normalize) fn assignment_name(word: &str) -> Option<&str> {
    word.split_once('=')
        .map(|(name, _)| name.strip_suffix('+').unwrap_or(name))
}

fn short_flags(option: &str) -> &str {
    option.get(1..).unwrap_or("")
}

impl Check<'_> {
    pub(super) fn stage(&self, stage: &Stage<'_>, modes: Modes, frame: Frame) -> Outcome {
        let words = stage_words(stage.tokens.iter().copied());
        let Some(head) = words.first() else {
            return Outcome::Skipped;
        };
        let literal_reference = frame.literal_reference;
        // The scanner keeps complete parenthesized programs as words. Arithmetic may
        // assign; a subshell inherits options but returns none.
        if head.starts_with('(') && !stage.tokens[0].quoted {
            if head.starts_with("((") {
                let expression = words.join(" ");
                if self.token(&expression)
                    || (literal_reference && !literal_arithmetic(&expression))
                {
                    return Outcome::Sets;
                }
            } else if head.ends_with(')') {
                let mut inner = head.chars();
                inner.next();
                inner.next_back();
                if self
                    .program(inner.as_str(), modes, frame.nested(Syntax::Program))
                    .0
                {
                    return Outcome::Sets;
                }
            } else if self.token(stage.text) {
                return Outcome::Sets;
            }
            return Outcome::Skipped;
        }
        // Complex control flow is not proof that a setter cannot execute.
        if CONTROL_WORDS.contains(&head.as_str()) && literal_reference {
            return Outcome::Sets;
        }
        let unwrapped = unwrap(
            &words,
            UnwrapOptions {
                stop_at_eval: true,
                ..UnwrapOptions::default()
            },
        );
        // Input may become an argument or variable name through a pipe, here-string,
        // heredoc or a file written earlier in this program.
        if literal_reference
            && unwrapped.effects.iter().any(|effect| match effect {
                WrapperEffect::Stdin => true,
                WrapperEffect::Environment(word) => {
                    !raw_shell_word_is_literal(word.split('=').next().unwrap_or(word))
                }
                _ => false,
            })
        {
            return Outcome::Sets;
        }
        // An assigned value can later become an environment name through export or env
        // expansion or a nameref; no local dataflow proof is required.
        if unwrapped.environment.iter().any(|change| {
            matches!(change, EnvironmentChange::Assign(key, value)
                if key == self.variable || self.token(value))
        }) {
            return Outcome::Sets;
        }
        let command = &unwrapped.words;
        let Some(program) = command.first() else {
            return Outcome::Skipped;
        };
        if literal_reference && program != "[" && !raw_shell_word_is_literal(program) {
            return Outcome::Sets;
        }
        let name = shell_command_name(program);
        let args = &command[1..];
        if literal_reference && INPUT_BUILTINS.contains(&name) {
            return Outcome::Sets;
        }
        if frame.syntax == Syntax::Program && modes.any_keyword() && self.keyword_assignment(stage)
        {
            return Outcome::Sets;
        }
        if self.builtin_sets(name, args, literal_reference) {
            return Outcome::Sets;
        }
        let mut stage_modes = shellopts_export(name, args, modes);
        if matches!(name, "set" | "setopt" | "unsetopt") {
            stage_modes = keyword_options(name, args, modes);
        }
        let mut deferred: Vec<&str> = Vec::new();
        if name == "alias" {
            deferred = args
                .iter()
                .filter_map(|word| word.split_once('=').map(|(_, value)| value))
                .collect();
            if literal_reference
                && args
                    .iter()
                    .any(|word| !word.contains('=') && !raw_shell_word_is_literal(word))
            {
                return Outcome::Sets;
            }
        } else if name == "trap" {
            let operands = match args.first() {
                Some(first) if first == "--" => &args[1..],
                _ => args,
            };
            if let Some(handler) = operands.first()
                && !matches!(handler.as_str(), "-p" | "-l" | "-")
            {
                deferred.push(handler);
            }
        }
        for body in deferred {
            if self.program(body, modes, frame.nested(Syntax::Program)).0 {
                return Outcome::Sets;
            }
        }
        if name == "eval" {
            let (found, eval_modes) =
                self.program(&args.join(" "), modes, frame.nested(Syntax::Program));
            if found {
                return Outcome::Sets;
            }
            stage_modes = eval_modes;
        } else {
            let execution = shell_execution(command, false, false);
            if execution.as_ref().is_some_and(|run| run.parse_only) {
                return Outcome::Skipped;
            }
            let mut child_modes = modes.map(|keyword, exported| {
                if exported {
                    (keyword, exported)
                } else {
                    (false, false)
                }
            });
            for change in &unwrapped.environment {
                match change {
                    EnvironmentChange::Clear => child_modes = Modes::PLAIN,
                    EnvironmentChange::Unset(key) if key == "SHELLOPTS" => {
                        child_modes = Modes::PLAIN;
                    }
                    EnvironmentChange::Assign(key, value) if key == "SHELLOPTS" => {
                        child_modes =
                            Modes::of(value.split(':').any(|option| option == "keyword"), true);
                    }
                    _ => {}
                }
            }
            if SHELLS.contains(&name)
                && let Some(keyword) = execution.as_ref().and_then(|run| run.keyword_mode)
            {
                child_modes = child_modes.map(|_, exported| (keyword, exported));
            }
            let dialect = if matches!(name, "bash" | "sh") {
                ShellDialect::Bash
            } else {
                frame.dialect
            };
            let syntax = if SHELLS.contains(&name) || matches!(name, "watch" | "su" | "ssh") {
                Syntax::Program
            } else {
                Syntax::Argv
            };
            let child = Frame {
                dialect,
                ..frame.nested(syntax)
            };
            for script in wrapper_scripts(std::slice::from_ref(&words), true) {
                if self.program(&script, child_modes, child).0 {
                    return Outcome::Sets;
                }
            }
            if (language_stage(command)
                || python_program(command).code.is_some()
                || matches!(name, "node" | "nodejs"))
                && self.token(&args.join(" "))
            {
                return Outcome::Sets;
            }
        }
        Outcome::Modes(stage_modes)
    }

    /// A keyword-mode assignment to the variable among the stage's words, read from their
    /// raw source with line continuations removed.
    fn keyword_assignment(&self, stage: &Stage<'_>) -> bool {
        let tokens: Vec<ShellToken> = stage.tokens.iter().map(|&token| token.clone()).collect();
        let outputs = kept_after_redirections(&tokens, true);
        let without_outputs: Vec<ShellToken> =
            outputs.iter().map(|&index| tokens[index].clone()).collect();
        kept_after_redirections(&without_outputs, false)
            .into_iter()
            .map(|index| outputs[index])
            .any(|index| {
                assignment_name(&stage.raw_words[index].replace("\\\n", "")) == Some(self.variable)
            })
    }

    fn builtin_sets(&self, name: &str, args: &[String], literal_reference: bool) -> bool {
        let unproven = |word: &str| {
            self.token(word) || (literal_reference && !raw_shell_word_is_literal(word))
        };
        match name {
            "let" => {
                return args.iter().any(|word| {
                    self.token(word) || (literal_reference && !literal_arithmetic(word))
                });
            }
            "unset" | "test" | "["
                if literal_reference
                    && (name == "unset" || args.iter().any(|word| word == "-v"))
                    && args.iter().any(|word| word.contains('[')) =>
            {
                return true;
            }
            "read" | "readarray" | "mapfile" | "getopts" | "set" => {
                return args.iter().any(|word| unproven(word));
            }
            "alias" => {
                return args
                    .iter()
                    .any(|word| word.contains('=') && self.token(word));
            }
            "trap" => {
                return args
                    .first()
                    .is_some_and(|first| !matches!(first.as_str(), "-p" | "-l" | "-"))
                    && self.token(&args.join(" "));
            }
            "printf" => {
                for (index, option) in args.iter().enumerate() {
                    if option == "--" || !option.starts_with('-') {
                        break;
                    }
                    if let Some(attached) = option.strip_prefix("-v") {
                        let target = if attached.is_empty() {
                            args.get(index + 1).map_or("", String::as_str)
                        } else {
                            attached
                        };
                        if unproven(target)
                            || args[index + 1..].iter().any(|value| self.token(value))
                        {
                            return true;
                        }
                    }
                }
            }
            _ => {}
        }
        if !DECLARATIONS.contains(&name) {
            return false;
        }
        let mut nameref = false;
        let mut arithmetic = matches!(name, "integer" | "float");
        let mut options = true;
        for word in args {
            if options && word == "--" {
                options = false;
                continue;
            }
            if options && word.starts_with(['-', '+']) {
                let flags = short_flags(word);
                let set = word.starts_with('-');
                if matches!(name, "declare" | "typeset") && flags.contains(['p', 'f']) {
                    return false;
                }
                if name == "declare" && flags.contains('F') {
                    return false;
                }
                if matches!(name, "declare" | "typeset" | "local") && flags.contains('n') {
                    nameref = set;
                }
                if matches!(name, "declare" | "typeset" | "local" | "integer" | "float")
                    && flags.contains('i')
                {
                    arithmetic = set;
                }
                if name == "typeset" && flags.contains(['E', 'F']) {
                    arithmetic = set;
                }
                continue;
            }
            options = false;
            let (target, value) = match word.split_once('=') {
                Some((target, value)) => (target, Some(value)),
                None => (word.as_str(), None),
            };
            // The attribute persists: later assignments or printf may evaluate an unknown
            // value even when this initializer is a numeric literal.
            if literal_reference
                && (!raw_shell_word_is_literal(target)
                    || (nameref && !value.is_some_and(raw_shell_word_is_literal))
                    || arithmetic)
            {
                return true;
            }
        }
        args.iter().any(|word| {
            word == self.variable || (assignment_name(word).is_some() && self.token(word))
        })
    }
}

/// `set -k`/`+k`, `set -o keyword`, and zsh's `setopt`/`unsetopt keyword`.
fn keyword_options(name: &str, args: &[String], mut modes: Modes) -> Modes {
    if matches!(name, "setopt" | "unsetopt") {
        for word in args {
            let option = word.to_lowercase().replace('_', "");
            if matches!(option.as_str(), "keyword" | "nokeyword") {
                let keyword = (name == "setopt") == (option == "keyword");
                modes = modes.map(|_, exported| (keyword, exported));
            }
        }
        return modes;
    }
    let mut index = 0;
    while index < args.len() {
        let option = &args[index];
        if option == "--" || !option.starts_with(['-', '+']) {
            break;
        }
        if matches!(option.as_str(), "-o" | "+o") {
            if args.get(index + 1).is_some_and(|value| value == "keyword") {
                let keyword = option == "-o";
                modes = modes.map(|_, exported| (keyword, exported));
            }
            index += 2;
            continue;
        }
        if !option.starts_with("--")
            && !option.starts_with("++")
            && short_flags(option).contains('k')
        {
            let keyword = option.starts_with('-');
            modes = modes.map(|_, exported| (keyword, exported));
        }
        index += 1;
    }
    modes
}

/// Carry the export attribute of `SHELLOPTS` through same-shell declarations and eval.
fn shellopts_export(name: &str, args: &[String], modes: Modes) -> Modes {
    if !matches!(name, "export" | "declare" | "typeset" | "local") {
        return modes;
    }
    let mut exported = (name == "export").then_some(true);
    let mut index = 0;
    while index < args.len() {
        let option = &args[index];
        if option == "--" {
            index += 1;
            break;
        }
        if !option.starts_with(['-', '+']) {
            break;
        }
        let flags = short_flags(option);
        if flags.contains('p') {
            return modes;
        }
        if name == "export" && option.starts_with('-') && flags.contains('n') {
            exported = Some(false);
        }
        if flags.contains('x') {
            exported = Some(option.starts_with('-'));
        }
        index += 1;
    }
    match exported {
        Some(exported)
            if args[index.min(args.len())..]
                .iter()
                .any(|word| word == "SHELLOPTS" || assignment_name(word) == Some("SHELLOPTS")) =>
        {
            modes.map(|keyword, _| (keyword, exported))
        }
        _ => modes,
    }
}
