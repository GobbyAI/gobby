use gobby_core::admission::is_py_space;
use serde_json::{Map, Value};

use super::pending_execution::PendingExecution;
use super::runner_outcomes::{runner_reported_failures, runner_reported_success};

pub(super) fn runner_summary_result(
    execution: &PendingExecution,
    output: &str,
) -> Option<Map<String, Value>> {
    if !is_test_runner(execution.literal_command.as_deref()?, 0) {
        return None;
    }
    let success = if runner_reported_failures(Some(output)) {
        false
    } else if runner_reported_success(Some(output)) {
        true
    } else {
        return None;
    };
    Some(Map::from_iter([
        ("success".into(), success.into()),
        ("output".into(), output.into()),
        (
            "outcome_provenance".into(),
            "codex.execution_chain.runner_output".into(),
        ),
    ]))
}

/// Interim recognition for single test commands. Its command families, wrappers
/// and options differ from Python's classifier. The A1-SECRETS binding pair
/// replaces this helper with the shared classifier.
fn is_test_runner(command: &str, depth: usize) -> bool {
    if depth >= 8 {
        return false;
    }
    let Some(words) = shell_words(command) else {
        return false;
    };
    let Some(words) = command_words(&words) else {
        return false;
    };
    let Some((head, args)) = words.split_first() else {
        return false;
    };
    let head = basename(head);
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    if matches!(head, "bash" | "sh" | "zsh" | "fish") {
        return matches!(args.as_slice(), ["-c" | "-lc", command] if is_test_runner(command, depth + 1));
    }
    if args.iter().any(|arg| {
        matches!(
            *arg,
            "--help" | "-h" | "--version" | "--collect-only" | "--no-run" | "--list" | "--fix"
        )
    }) {
        return false;
    }
    match head {
        "pytest" | "vitest" | "jest" => true,
        "python" | "python3" => matches!(
            args.as_slice(),
            ["-m", "pytest", ..] | ["-m", "coverage", "run", ..]
        ),
        "coverage" => args.starts_with(&["run"]),
        "cargo" => args.starts_with(&["test"]) || args.starts_with(&["nextest", "run"]),
        "go" | "playwright" | "deno" => args.starts_with(&["test"]),
        "npm" | "pnpm" | "yarn" | "bun" => {
            args.starts_with(&["test"]) || args.starts_with(&["run", "test"])
        }
        _ => false,
    }
}

fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        let mut bytes = name.bytes();
        bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
}

fn command_words(mut words: &[String]) -> Option<&[String]> {
    const UV_VALUES: &[&str] = &[
        "--python",
        "-p",
        "--with",
        "--with-editable",
        "--with-requirements",
        "--project",
        "--directory",
        "--env-file",
        "--package",
        "--group",
        "--only-group",
        "--no-group",
        "--extra",
        "--index",
        "--default-index",
        "--index-url",
        "--extra-index-url",
        "--find-links",
        "--resolution",
        "--prerelease",
        "--config-file",
        "--cache-dir",
    ];
    const NPX_VALUES: &[&str] = &["--package", "-p", "--call", "-c", "--workspace", "-w"];
    for _ in 0..=8 {
        let first = words.iter().position(|word| !assignment(word))?;
        words = &words[first..];
        let tail = &words[1..];
        let head = basename(&words[0]);
        let subcommand = tail.first().map(String::as_str);
        words = match (head, subcommand) {
            ("uv", Some("run")) => strip_options(&tail[1..], UV_VALUES)?,
            ("npx" | "bunx", _) => strip_options(tail, NPX_VALUES)?,
            ("npm" | "pnpm" | "yarn", Some("exec")) => strip_options(&tail[1..], NPX_VALUES)?,
            ("poetry" | "pdm" | "pipenv" | "hatch" | "rye", Some("run"))
            | ("bundle", Some("exec"))
            | ("rtk", Some("proxy" | "bypass")) => strip_options(&tail[1..], &[])?,
            ("rtk" | "env" | "command" | "setsid" | "unbuffer" | "chronic", _) => {
                strip_options(tail, &[])?
            }
            ("timeout", _) => {
                strip_options(tail, &["-k", "--kill-after", "-s", "--signal"])?.get(1..)?
            }
            ("nice", _) => strip_options(tail, &["-n", "--adjustment"])?,
            ("ionice", _) => strip_options(tail, &["-c", "--class", "-n", "--classdata"])?,
            ("arch", _) => strip_options(tail, &[])?,
            _ => return Some(words),
        };
    }
    None
}

fn strip_options<'a>(mut words: &'a [String], takes_value: &[&str]) -> Option<&'a [String]> {
    while let Some(option) = words
        .first()
        .map(String::as_str)
        .filter(|word| word.starts_with('-'))
    {
        words = words.get(if takes_value.contains(&option) { 2 } else { 1 }..)?;
        if option == "--" {
            break;
        }
    }
    Some(words)
}

pub(crate) fn shell_words(command: &str) -> Option<Vec<String>> {
    let mut result = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quote = None;
    let mut chars = command.chars();
    while let Some(character) = chars.next() {
        match (quote, character) {
            (Some(expected), character) if expected == character => quote = None,
            (Some('"'), '\\') => {
                let next = chars.next()?;
                if !matches!(next, '\\' | '"' | '$' | '`' | '\n') {
                    word.push('\\');
                }
                if next != '\n' {
                    word.push(next);
                }
            }
            (None, '\\') => {
                let next = chars.next()?;
                if next != '\n' {
                    word.push(next);
                    started = true;
                }
            }
            (None, '\'' | '"') => {
                started = true;
                quote = Some(character);
            }
            (None | Some('"'), '$' | '`') => return None,
            (None, ';' | '|' | '&' | '(' | ')' | '<' | '>' | '\n' | '\r') => return None,
            (None, '#') if !started => break,
            (None, character) if is_py_space(character) => {
                if started {
                    result.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            _ => {
                word.push(character);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if started {
        result.push(word);
    }
    Some(result)
}
