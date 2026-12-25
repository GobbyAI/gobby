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

/// Prove the directory of a leading formatter, optionally preceded by a literal cd.
/// Later segments cannot supply its directory or introduce another directory or formatter.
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
    let formatter = segments.get(usize::from(cd))?;
    let words = |segment: &super::segments::ShellSegment| {
        segment
            .tokens
            .iter()
            .map(|token| token.value.clone())
            .collect::<Vec<_>>()
    };
    let parts = words(formatter);
    if !formatter_mutates(&parts) || starts_elsewhere(&parts) {
        return None;
    }
    for segment in &segments[usize::from(cd) + 1..] {
        let parts = words(segment);
        if !matches!(segment.separator_before.as_deref(), Some("&&" | ";" | "|"))
            || formatter_mutates(&parts)
            || starts_elsewhere(&parts)
            || !env_directory_operands(&parts).is_empty()
            || matches!(
                parts.first()?.rsplit('/').next()?,
                "cd" | "pushd" | "popd" | "eval"
            )
            || shell_execution(&parts, false, false).is_some()
        {
            return None;
        }
    }
    if cd {
        let end = scan.spans.get(*formatter.positions.last()?)?.1;
        literal_shell_workdir(text.slice(0, end))
    } else {
        cwd.filter(|path| path.is_absolute())?
            .to_str()
            .map(str::to_owned)
    }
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
