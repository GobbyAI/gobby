//! Literal working-directory proof (`src/gobby/hooks/shell_execution.py:21-76`).

use std::path::Path;

use super::canonical::starts_elsewhere;
use super::commands::{formatter_mutates, raw_shell_word_is_literal, unwrap_execution_command};
use super::cwd::literal_cd_target;
use super::env::env_directory_operands;
use super::execution::shell_execution;
use super::segments::split_shell_segments;
use super::shell::{ShellDialect, scan_shell_command};
use super::syntax::ShellText;
use super::words::{EnvironmentChange, UnwrapOptions, unwrap};

/// Commands that can change this shell's directory or what a later command does there.
const SHELL_STATE_WORDS: [&str; 11] = [
    "cd", "pushd", "popd", "eval", "source", "export", "set", "builtin", "command", "trap", "exec",
];

/// Prove the directory of the one formatter in a chain, optionally preceded by a literal cd.
/// The caller has proven every other command read-only. No other segment may introduce another
/// directory or formatter, and none before the formatter may change this shell's state.
pub fn literal_formatter_workdir(command: &str, cwd: Option<&Path>) -> Option<String> {
    if command.chars().count() > 16_384 {
        return None;
    }
    let scan = scan_shell_command(command, ShellDialect::Bash).ok()?;
    if scan.tokens.len() > 512 || !scan.heredocs.is_empty() || scan.spans.len() != scan.tokens.len()
    {
        return None;
    }
    let text = ShellText::new(command);
    for (token, &(start, end)) in scan.tokens.iter().zip(&scan.spans) {
        if !raw_shell_word_is_literal(text.slice(start, end))
            || (!token.quoted && token.value.contains(['(', ')', '{', '}']))
        {
            return None;
        }
    }
    let segments = split_shell_segments(&scan.tokens);
    let cd = segments.first()?.tokens.first()?.value == "cd";
    let first = usize::from(cd);
    let mut formatted = false;
    for (index, segment) in segments.iter().enumerate().skip(first) {
        let parts: Vec<_> = segment
            .tokens
            .iter()
            .map(|token| token.value.clone())
            .collect();
        let joined = match segment.separator_before.as_deref() {
            Some("&&" | "|") => true,
            // After a failed cd, a `;` would still run the formatter, in another directory.
            Some(";") => formatted || !cd,
            _ => false,
        };
        if (index > first && !joined) || starts_elsewhere(&parts) {
            return None;
        }
        if formatter_mutates(&parts) {
            if formatted {
                return None;
            }
            formatted = true;
            continue;
        }
        if !env_directory_operands(&parts).is_empty()
            || matches!(
                parts.first()?.rsplit('/').next()?,
                "cd" | "pushd" | "popd" | "eval"
            )
            || shell_execution(&parts, false, false).is_some()
            || (!formatted && changes_shell_state(&parts))
        {
            return None;
        }
    }
    if !formatted {
        return None;
    }
    if cd {
        let end = scan.spans.get(*segments.get(1)?.positions.last()?)?.1;
        literal_shell_workdir(text.slice(0, end))
    } else {
        cwd.filter(|path| path.is_absolute())?
            .to_str()
            .map(str::to_owned)
    }
}

/// Whether a command may leave this shell changed for the next one. A state word counts
/// anywhere, because a keyword such as `do` or `time` may stand before it.
fn changes_shell_state(parts: &[String]) -> bool {
    unwrap(parts, UnwrapOptions::default()).words.is_empty()
        || parts
            .iter()
            .any(|word| SHELL_STATE_WORDS.contains(&word.as_str()))
}

/// Prove a literal directory for a two-command shell chain without execution.
/// Ambiguous or unsupported syntax grants no directory proof.
pub fn literal_shell_workdir(command: &str) -> Option<String> {
    if command.chars().count() > 16_384 {
        return None;
    }
    let scan = scan_shell_command(command, ShellDialect::Bash).ok()?;
    if scan.tokens.len() > 512 || !scan.heredocs.is_empty() {
        return None;
    }
    let segments = split_shell_segments(&scan.tokens);
    let [first, second] = segments.as_slice() else {
        return None;
    };
    if second.separator_before.as_deref() != Some("&&") {
        return None;
    }
    let first_words: Vec<_> = first
        .tokens
        .iter()
        .map(|token| token.value.clone())
        .collect();
    if first_words.first().map(String::as_str) != Some("cd")
        || !(first_words.len() == 2 || (first_words.len() == 3 && first_words[1] == "--"))
    {
        return None;
    }
    let target = literal_cd_target(&first_words)?;
    if !Path::new(&target).is_absolute()
        || scan.tokens.len() != first.tokens.len() + second.tokens.len() + 1
        || scan.spans.len() != scan.tokens.len()
    {
        return None;
    }
    let text = ShellText::new(command);
    for (token, &(start, end)) in scan.tokens.iter().zip(&scan.spans) {
        if !raw_shell_word_is_literal(text.slice(start, end))
            || (!token.quoted && token.value.contains(['(', ')', '{', '}']))
        {
            return None;
        }
    }
    let mut words: Vec<_> = second
        .tokens
        .iter()
        .map(|token| token.value.clone())
        .collect();
    for _ in 0..512 {
        if words.is_empty()
            || !env_directory_operands(&words).is_empty()
            || starts_elsewhere(&words)
        {
            return None;
        }
        let unwrapped = unwrap(&words, UnwrapOptions::default());
        if unwrapped.environment.iter().any(|change| {
            matches!(change, EnvironmentChange::Assign(key, _) if matches!(key.as_str(), "UV_WORKING_DIR" | "UV_ENV_FILE"))
        }) {
            return None;
        }
        let execution = unwrap_execution_command(&unwrapped.words, None);
        if execution.cwd.is_some() || !execution.directory_proven {
            return None;
        }
        let parts = execution.parts?;
        if parts == words {
            let name = parts.first()?.rsplit('/').next()?;
            if matches!(name, "cd" | "pushd" | "popd" | "eval")
                || shell_execution(&parts, false, false).is_some()
            {
                return None;
            }
            return Some(target);
        }
        words = parts;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proven(command: &str) -> Option<String> {
        literal_formatter_workdir(command, Some(Path::new("/work")))
    }

    #[test]
    fn commands_that_keep_the_directory_may_precede_the_formatter() {
        for command in [
            "cargo fmt",
            "sed -n '1,2p' a.rs; gcode symbol-at a.rs:1; rg -n x . | head; cargo fmt -p probe",
            "git status && rustfmt a.rs && git diff --stat",
        ] {
            assert_eq!(proven(command).as_deref(), Some("/work"), "{command}");
        }
        for command in [
            "cd /other && cargo fmt; git status",
            "cd /other && rg x . | head && cargo fmt",
        ] {
            assert_eq!(proven(command).as_deref(), Some("/other"), "{command}");
        }
    }

    #[test]
    fn a_directory_that_may_change_first_stays_unproven() {
        for command in [
            "rg x .; cd /other; cargo fmt",
            "rg x . && cd /other && cargo fmt",
            "rg x .; pushd /other; cargo fmt",
            "builtin cd /other; cargo fmt",
            "command cd /other; cargo fmt",
            "time cd /other; cargo fmt",
            "if true; then cd /other; fi; cargo fmt",
            "source other.sh; cargo fmt",
            "export A=/other; cargo fmt",
            "A=/other; cargo fmt",
            "eval x; cargo fmt",
            "env -C /other ls; cargo fmt",
            "bash -c 'cd /other'; cargo fmt",
            "f() { cd /other; }; f; cargo fmt",
            r#"rg "$X" .; cargo fmt"#,
            // A failed cd leaves the formatter in the first directory.
            "cd /other; rg x .; cargo fmt",
            "cd /other && rg x .; cargo fmt",
            "rg x . || cargo fmt",
            "rg x . & cargo fmt",
            "rg x .\ncargo fmt",
            "cargo fmt; cargo fmt",
            "rg x .",
        ] {
            assert_eq!(proven(command), None, "{command}");
        }
    }
}
