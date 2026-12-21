//! Whether shell expansion in a command could hide one of the protected command words, as
//! `src/gobby/workflows/approval_brace_guard.py` decides it.
//!
//! Commands are read as text and never expanded or run. An argv launcher can run any of its
//! operands, so every word of every subject is checked, with two exceptions: the operands of
//! commands known to take data, and the source of one literal language heredoc. Text this
//! cannot read answers true. The guard cannot follow variable values.

mod git;
mod git_subcommands;
mod slots;
mod subjects;
mod words;

use super::{ShellParseError, scan_shell_command};
use crate::normalize::compound::{SpannedToken, process_substitution_bodies};
use crate::normalize::shell::{ShellDialect, ShellScan};
use crate::normalize::syntax::ShellText;
use crate::normalize::words::{UnwrapOptions, unwrap};

pub(crate) use git::{GIT_FLAGS, GIT_VALUE_OPTIONS};
use subjects::Subject;

/// The bound on nested braces, wrappers and scripts; text past it is unreadable.
const MAX_DEPTH: usize = 32;

/// Syntax that cannot establish that a command is safe. It carries no command text.
#[derive(Debug)]
struct Unreadable;

impl From<ShellParseError> for Unreadable {
    fn from(_: ShellParseError) -> Self {
        Self
    }
}

type Guarded<T> = Result<T, Unreadable>;

/// Whether an expansion in `command` could produce a protected word
/// (`approval_command_word_expansion`).
pub(crate) fn command_word_expansion(command: &str) -> bool {
    expands(command).unwrap_or(true)
}

fn expands(command: &str) -> Guarded<bool> {
    let (subjects, setup) = subjects::collect(command)?;
    for subject in &subjects {
        if slots::command_slots(subject, setup)? || hides_protected_word(subject, setup.strict)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn hides_protected_word(subject: &Subject, strict: bool) -> Guarded<bool> {
    let text = ShellText::new(&subject.text);
    let (config, data) = if strict {
        Default::default()
    } else {
        (
            slots::config_operands(&text, &subject.scan)?,
            slots::data_operands(&text, &subject.scan)?,
        )
    };
    let tokens: Vec<SpannedToken> = subject
        .scan
        .tokens
        .iter()
        .zip(&subject.scan.spans)
        .map(|(token, &span)| SpannedToken {
            token: token.clone(),
            span,
            raw: text.slice(span.0, span.1).to_owned(),
        })
        .collect();
    let (owner, _) = process_substitution_bodies(&tokens, &subject.text)?;
    for word in owner {
        if config.contains(&word.span) {
            continue;
        }
        let value = data.get(&word.span);
        let start = word.span.0 + value.copied().unwrap_or(0);
        if words::protected_word(text.slice(start, word.span.1), value.is_some())? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn scanned(text: &str) -> Guarded<ShellScan> {
    let scan = scan_shell_command(text, ShellDialect::Bash)?;
    // Python pairs these with `zip(strict=True)`, which raises on a mismatch.
    if scan.tokens.len() != scan.spans.len() {
        return Err(Unreadable);
    }
    Ok(scan)
}

fn unwrapped(words: &[String]) -> Vec<String> {
    unwrap(words, UnwrapOptions::default()).words
}
