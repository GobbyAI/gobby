//! Transparent command prefixes: env, utilities and assignments (`_normalization_env.py`).

use regex::Regex;
use std::sync::LazyLock;

use super::words::rtk_git;

pub(crate) const UNRESOLVED_DIRECTORY: &str = "$GOBBY_UNRESOLVED_DIRECTORY";
pub(crate) const UNRESOLVED_WRAPPER: &str = "$GOBBY_UNRESOLVED_WRAPPER";

static DURATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A(?:\d+(?:\.\d*)?|\.\d+)[smhd]?\z").expect("duration pattern"));
static ASSIGNMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[A-Za-z_][A-Za-z0-9_]*\+?=").expect("assignment pattern"));
static TIME_REPORT_FLAGS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A-[hlpqv]+\z").expect("time flag pattern"));
static SIGNED_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[+-]?\d+\z").expect("number pattern"));
static NICE_ADJUSTMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A(?:[+-]\d+|-n[+-]?\d+|--adjustment=[+-]?\d+)\z").expect("nice pattern")
});

fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn unresolved() -> Vec<String> {
    vec![UNRESOLVED_WRAPPER.to_owned()]
}

/// Unwrap `env`; the last chdir wins within one invocation.
pub(crate) fn env_command(parts: &[String]) -> (Vec<String>, Vec<String>) {
    if parts.first().is_none_or(|word| basename(word) != "env") {
        return (parts.to_vec(), Vec::new());
    }
    let mut index = 1;
    let mut directories = Vec::new();
    while let Some(word) = parts.get(index) {
        let word = word.as_str();
        if word == "--" {
            index += 1;
            while parts.get(index).is_some_and(|word| word.contains('=')) {
                index += 1;
            }
            break;
        }
        if matches!(word, "--help" | "--version") {
            return (Vec::new(), Vec::new());
        }
        if matches!(
            word,
            "-i" | "--ignore-environment"
                | "-"
                | "-v"
                | "--debug"
                | "-0"
                | "--null"
                | "--list-signal-handling"
                | "--block-signal"
                | "--default-signal"
                | "--ignore-signal"
        ) || ["--block-signal=", "--default-signal=", "--ignore-signal="]
            .iter()
            .any(|prefix| word.starts_with(prefix))
        {
            index += 1;
        } else if matches!(
            word,
            "-C" | "--chdir" | "-u" | "--unset" | "-a" | "--argv0" | "-P"
        ) {
            let Some(value) = parts.get(index + 1) else {
                return (unresolved(), Vec::new());
            };
            if matches!(word, "-C" | "--chdir") {
                directories = vec![value.clone()];
            }
            index += 2;
        } else if ["--chdir=", "-C", "--unset=", "-u", "--argv0=", "-a", "-P"]
            .iter()
            .any(|prefix| word.starts_with(prefix))
        {
            if let Some(directory) = word.strip_prefix("--chdir=") {
                directories = vec![directory.to_owned()];
            } else if let Some(directory) = word.strip_prefix("-C") {
                directories = vec![directory.to_owned()];
            }
            index += 1;
        } else if word.starts_with('-') {
            return (unresolved(), Vec::new());
        } else if word.contains('=') {
            index += 1;
        } else {
            break;
        }
    }
    (parts[index.min(parts.len())..].to_vec(), directories)
}

/// Unwrap utility commands using their option and operand boundaries.
pub(crate) fn utility_command(parts: &[String]) -> Vec<String> {
    let Some(first) = parts.first() else {
        return Vec::new();
    };
    if let Some(git) = rtk_git(parts) {
        return git.to_vec();
    }
    let name = basename(first);
    if !matches!(name, "nohup" | "timeout" | "nice" | "time" | "stdbuf") {
        return parts.to_vec();
    }
    let mut index = 1;
    while let Some(word) = parts.get(index) {
        let word = word.as_str();
        let starts = |prefixes: &[&str]| prefixes.iter().any(|prefix| word.starts_with(prefix));
        if word == "--" {
            index += 1;
            break;
        }
        if matches!(word, "--help" | "--version") {
            return Vec::new();
        }
        let takes_value = match name {
            "time"
                if TIME_REPORT_FLAGS.is_match(word)
                    || matches!(word, "--portability" | "--quiet" | "--verbose") =>
            {
                false
            }
            "time" if matches!(word, "-f" | "--format") => true,
            "time" if word.starts_with("--format=") => false,
            "timeout"
                if matches!(
                    word,
                    "--foreground" | "--preserve-status" | "--verbose" | "-v"
                ) =>
            {
                false
            }
            "timeout" if matches!(word, "-s" | "--signal" | "-k" | "--kill-after") => true,
            "timeout" if starts(&["--signal=", "--kill-after=", "-s", "-k"]) => false,
            "nice" if matches!(word, "-n" | "--adjustment") => {
                if !parts
                    .get(index + 1)
                    .is_some_and(|value| SIGNED_NUMBER.is_match(value))
                {
                    return unresolved();
                }
                true
            }
            "nice" if NICE_ADJUSTMENT.is_match(word) => false,
            "stdbuf"
                if matches!(
                    word,
                    "-i" | "-o" | "-e" | "--input" | "--output" | "--error"
                ) =>
            {
                true
            }
            "stdbuf" if starts(&["-i", "-o", "-e", "--input=", "--output=", "--error="]) => false,
            _ if word.starts_with('-') => return unresolved(),
            _ => break,
        };
        if takes_value {
            if index + 1 >= parts.len() {
                return unresolved();
            }
            index += 2;
        } else {
            index += 1;
        }
    }
    if name == "timeout" {
        if !parts.get(index).is_some_and(|word| DURATION.is_match(word)) {
            return unresolved();
        }
        index += 1;
    }
    parts[index.min(parts.len())..].to_vec()
}

/// One transparent prefix: an assignment, a keyword, `command`/`builtin`, env or a utility.
pub(crate) fn prefix(parts: &[String]) -> (Vec<String>, Vec<String>) {
    if let Some(first) = parts.first() {
        if ASSIGNMENT.is_match(first) || matches!(first.as_str(), "do" | "then" | "else" | "!") {
            return (parts[1..].to_vec(), Vec::new());
        }
        if matches!(first.as_str(), "command" | "builtin") {
            let options: &[&str] = if first == "command" {
                &["-p", "--"]
            } else {
                &["--"]
            };
            let mut index = 1;
            while parts
                .get(index)
                .is_some_and(|word| options.contains(&word.as_str()))
            {
                index += 1;
            }
            if parts.get(index).is_some_and(|word| !word.starts_with('-')) {
                return (parts[index..].to_vec(), Vec::new());
            }
        }
    }
    let (command, directories) = env_command(parts);
    if command == parts {
        (utility_command(parts), Vec::new())
    } else {
        (command, directories)
    }
}

pub(crate) fn strip_shell_wrappers(parts: &[String]) -> Vec<String> {
    let mut remaining = parts.to_vec();
    while !remaining.is_empty() {
        let (command, _) = prefix(&remaining);
        if command == remaining {
            break;
        }
        remaining = command;
    }
    remaining
}

/// Collect env cwd operands through every supported transparent prefix.
pub(crate) fn env_directory_operands(parts: &[String]) -> Vec<String> {
    let mut directories = Vec::new();
    let mut remaining = parts.to_vec();
    while !remaining.is_empty() {
        let (command, changes) = prefix(&remaining);
        if command == remaining {
            break;
        }
        directories.extend(changes);
        remaining = command;
    }
    directories
}
