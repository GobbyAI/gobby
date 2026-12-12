//! Argument-only shell review predicates from `condition_helpers.py`.

use gobby_runtime::classifier::shlex::shell_command_segments;

use crate::condition::value::Value;
use crate::condition::{Args, HelperError};
use crate::normalize::{UV_VALUE_OPTIONS, shell_command_name};

const GIT_VALUE_OPTIONS: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--exec-path",
];
const GIT_FLAGS: &[&str] = &[
    "--no-pager",
    "--paginate",
    "-p",
    "--bare",
    "--literal-pathspecs",
    "--no-optional-locks",
];

pub(super) fn evaluate(
    args: &Args,
    predicate: fn(&[String]) -> bool,
) -> Result<Value, HelperError> {
    let command = match (args.positional.as_slice(), args.keywords.as_slice()) {
        ([command], []) => command,
        ([], keywords) if keywords.iter().all(|(key, _)| key.as_ref() == "command") => {
            // The Python evaluator builds a dict of keywords, so the last value wins.
            &keywords.last().ok_or(HelperError::Exception)?.1
        }
        _ => return Err(HelperError::Exception),
    };
    let Value::Str(command) = command else {
        return Ok(Value::Bool(false));
    };
    Ok(Value::Bool(
        !command.trim().is_empty()
            && shell_command_segments(command)
                .iter()
                .any(|segment| predicate(segment)),
    ))
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, value)) = token.split_once('=') else {
        return false;
    };
    let mut name = name.bytes();
    name.next().is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && name.all(|c| c.is_ascii_alphanumeric() || c == b'_')
        // Python's `$` permits a single trailing newline after `.*`.
        && !value.strip_suffix('\n').unwrap_or(value).contains('\n')
}

fn strip_env(tokens: &[String]) -> &[String] {
    let start = tokens
        .iter()
        .take_while(|token| is_env_assignment(token))
        .count();
    &tokens[start..]
}

fn strip_prefixes(mut tokens: &[String]) -> &[String] {
    loop {
        tokens = strip_env(tokens);
        match tokens {
            [head, tail @ ..]
                if matches!(head.as_str(), "sudo" | "command" | "do" | "then" | "else") =>
            {
                tokens = tail;
            }
            _ => return tokens,
        }
    }
}

fn strip_uv_run(tokens: &[String]) -> &[String] {
    let [launcher, run, command @ ..] = tokens else {
        return tokens;
    };
    if shell_command_name(launcher) != "uv" || run != "run" {
        return tokens;
    }
    let mut command = command;
    while let [option, tail @ ..] = command {
        if !option.starts_with('-') {
            break;
        }
        if option == "--" {
            return tail;
        }
        command = if UV_VALUE_OPTIONS.contains(&option.as_str()) {
            tail.get(1..).unwrap_or_default()
        } else {
            tail
        };
    }
    command
}

pub(super) fn gcode(segment: &[String]) -> bool {
    strip_env(segment)
        .first()
        .is_some_and(|word| shell_command_name(word) == "gcode")
}

pub(super) fn ocr(segment: &[String]) -> bool {
    let [head, arguments @ ..] = strip_uv_run(strip_prefixes(segment)) else {
        return false;
    };
    shell_command_name(head) == "ocr"
        && arguments
            .windows(2)
            .any(|pair| pair[0] == "delegate" && pair[1] == "rule")
}

pub(super) fn git(segment: &[String]) -> bool {
    let [head, arguments @ ..] = strip_prefixes(segment) else {
        return false;
    };
    if shell_command_name(head) != "git" {
        return false;
    }
    let mut arguments = arguments.iter().map(String::as_str);
    while let Some(word) = arguments.next() {
        if GIT_VALUE_OPTIONS.contains(&word) {
            let _ = arguments.next();
        } else if !GIT_FLAGS.contains(&word)
            && !word
                .split_once('=')
                .is_some_and(|(option, _)| GIT_VALUE_OPTIONS.contains(&option))
        {
            // Spend the review on the subcommand regardless of its arguments.
            return matches!(
                word,
                "commit" | "merge" | "rebase" | "cherry-pick" | "revert"
            );
        }
    }
    false
}
