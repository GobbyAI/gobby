use super::syntax::providers::is_identifier;
use std::collections::VecDeque;

/// Python's `shlex.quote`.
pub(crate) fn shlex_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    let safe = |ch: char| ch.is_ascii_alphanumeric() || "_@%+=:,./-".contains(ch);
    if value.chars().all(safe) {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// Python's `shlex.join`.
pub(crate) fn shlex_join<S: AsRef<str>>(words: &[S]) -> String {
    words
        .iter()
        .map(|word| shlex_quote(word.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn option_word_count(
    option: &str,
    values: &[&str],
    infer_long: bool,
    flags: &[&str],
) -> usize {
    if values.contains(&option) {
        return 2;
    }
    if option.starts_with("--") {
        return 1 + usize::from(
            infer_long
                && !option.contains('=')
                && !flags.contains(&option)
                && values.iter().any(|value| value.starts_with(option)),
        );
    }
    let mut letters = option.chars().skip(1).peekable();
    while let Some(letter) = letters.next() {
        if values.iter().any(|value| {
            value
                .strip_prefix('-')
                .is_some_and(|key| key.starts_with(letter) && key.chars().count() == 1)
        }) {
            return if letters.peek().is_none() { 2 } else { 1 };
        }
    }
    1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnvSplitError {
    TrailingEscape,
    InvalidEscape,
    DynamicExpansion,
    UnclosedQuote,
}

pub(crate) fn split_env_argv(source: &str) -> Result<Vec<String>, EnvSplitError> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut started = false;
    let mut chars = source.chars().peekable();
    while let Some(mut ch) = chars.next() {
        if quote.is_none() && " \t\n\u{b}\u{c}\r".contains(ch) {
            if started {
                words.push(std::mem::take(&mut word));
                started = false;
            }
            continue;
        }
        if ch == '#' && !started {
            break;
        }
        if matches!(ch, '\'' | '"') && quote.is_none_or(|active| active == ch) {
            quote = if quote.is_some() { None } else { Some(ch) };
            started = true;
            continue;
        }
        if ch == '\\' && (quote != Some('\'') || matches!(chars.peek(), Some('\\' | '\''))) {
            ch = chars.next().ok_or(EnvSplitError::TrailingEscape)?;
            if ch == '_' && quote.is_none() {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
                continue;
            }
            if ch == 'c' && quote.is_none() {
                break;
            }
            ch = match ch {
                '_' if quote == Some('"') => ' ',
                'f' => '\u{c}',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'v' => '\u{b}',
                '"' | '\'' | '#' | '$' | '\\' => ch,
                _ => return Err(EnvSplitError::InvalidEscape),
            };
        } else if ch == '$' && quote != Some('\'') {
            return Err(EnvSplitError::DynamicExpansion);
        }
        word.push(ch);
        started = true;
    }
    if quote.is_some() {
        return Err(EnvSplitError::UnclosedQuote);
    }
    if started {
        words.push(word);
    }
    Ok(words)
}

#[derive(Default)]
pub(crate) struct UnwrapOptions {
    pub(crate) stop_at_xargs: bool,
    pub(crate) stop_at_eval: bool,
}

#[allow(
    dead_code,
    reason = "environment payloads are consumed by segment assembly"
)]
pub(crate) enum EnvironmentChange {
    Clear,
    Unset(String),
    Assign(String, String),
}
#[allow(dead_code, reason = "wrapper effects are consumed by segment assembly")]
pub(crate) enum WrapperEffect {
    Stdin,
    Cwd(String),
    Output(String),
    Environment(String),
}

#[derive(Default)]
pub(crate) struct Unwrapped {
    pub(crate) words: Vec<String>,
    pub(crate) environment: Vec<EnvironmentChange>,
    pub(crate) effects: Vec<WrapperEffect>,
}

const ENV_VALUES: &[&str] = &[
    "-u",
    "--unset",
    "-C",
    "--chdir",
    "-P",
    "-a",
    "--argv0",
    "--env0-from",
    "--quoting-style",
];
const SUDO_FLAGS: &[&str] = &[
    "--background",
    "--preserve-env",
    "--edit",
    "--set-home",
    "--login",
    "--remove-timestamp",
    "--list",
    "--preserve-groups",
    "--shell",
    "--validate",
    "--askpass",
    "--bell",
    "--help",
    "--reset-timestamp",
    "--no-update",
    "--non-interactive",
    "--stdin",
    "--version",
];

fn wrapper_values(name: &str) -> Option<&'static [&'static str]> {
    Some(match name {
        "env" => ENV_VALUES,
        "exec" => &["-a"],
        "nice" => &["-n", "--adjustment"],
        "timeout" => &["-s", "--signal", "-k", "--kill-after"],
        "sudo" => &[
            "-u",
            "-g",
            "-h",
            "-p",
            "-C",
            "-D",
            "-R",
            "-T",
            "-U",
            "-a",
            "-c",
            "-r",
            "-t",
            "--user",
            "--group",
            "--host",
            "--prompt",
            "--chdir",
            "--chroot",
            "--close-from",
            "--command-timeout",
            "--other-user",
            "--auth-type",
            "--login-class",
            "--role",
            "--type",
        ],
        "time" => &["-f", "-o", "--format", "--output"],
        "stdbuf" => &["-i", "-o", "-e", "--input", "--output", "--error"],
        "xargs" => &[
            "-a",
            "-I",
            "-J",
            "-n",
            "-P",
            "-L",
            "-s",
            "-E",
            "-d",
            "-R",
            "-S",
            "--arg-file",
            "--max-args",
            "--max-chars",
            "--max-procs",
            "--process-slot-var",
            "--delimiter",
        ],
        "command" | "builtin" | "nohup" | "setsid" => &[],
        _ => return None,
    })
}

pub(crate) fn assignment(word: &str) -> Option<(&str, &str)> {
    let (key, value) = word.split_once('=')?;
    let key = key.strip_suffix('+').unwrap_or(key);
    let mut bytes = key.bytes();
    let valid = bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    valid.then_some((key, value))
}

fn short_options(option: &str) -> impl Iterator<Item = (char, &str)> {
    option
        .char_indices()
        .skip(1)
        .map(|(index, letter)| (letter, &option[index + letter.len_utf8()..]))
}

fn env_split<'a>(
    option: &'a str,
    following: Option<&'a str>,
    changes: &mut Vec<EnvironmentChange>,
) -> Option<(Option<&'a str>, usize)> {
    if option.starts_with("--") {
        let (flag, attached) = option
            .split_once('=')
            .map_or((option, None), |(flag, value)| (flag, Some(value)));
        match flag {
            "--ignore-environment" => changes.push(EnvironmentChange::Clear),
            "--unset" => {
                if let Some(key) = attached.or(following) {
                    changes.push(EnvironmentChange::Unset(key.into()));
                }
            }
            _ => {}
        }
        return (flag.len() > 2 && "--split-string".starts_with(flag))
            .then_some((attached.or(following), 1 + usize::from(attached.is_none())));
    }
    if option == "-" {
        changes.push(EnvironmentChange::Clear);
    }
    for (letter, attached) in short_options(option) {
        let operand = if attached.is_empty() {
            following
        } else {
            Some(attached)
        };
        match letter {
            'i' => changes.push(EnvironmentChange::Clear),
            'u' => {
                if let Some(key) = operand {
                    changes.push(EnvironmentChange::Unset(key.into()));
                }
            }
            'S' => return Some((operand, 1 + usize::from(attached.is_empty()))),
            _ => {}
        }
        if ENV_VALUES.contains(&format!("-{letter}").as_str()) {
            break;
        }
    }
    None
}

fn path_effect(
    name: &str,
    option: &str,
    following: &str,
    values: &[&str],
) -> Option<WrapperEffect> {
    let (key, value) = if option.starts_with("--") {
        let (key, value) = option.split_once('=').unwrap_or((option, following));
        let key = if values.contains(&key) {
            key
        } else {
            let mut candidates = values
                .iter()
                .copied()
                .filter(|candidate| candidate.starts_with(key));
            let matched = candidates.next()?;
            if candidates.next().is_some() {
                return None;
            }
            matched
        };
        (key, value)
    } else {
        short_options(option).find_map(|(letter, attached)| {
            values
                .iter()
                .copied()
                .find(|flag| {
                    flag.strip_prefix('-')
                        .is_some_and(|key| key.starts_with(letter) && key.chars().count() == 1)
                })
                .map(|flag| {
                    (
                        flag,
                        if attached.is_empty() {
                            following
                        } else {
                            attached
                        },
                    )
                })
        })?
    };
    match (name, key) {
        ("sudo", "-D" | "--chdir") | ("env", "-C" | "--chdir") => {
            Some(WrapperEffect::Cwd(value.into()))
        }
        ("time", "-o" | "--output") => Some(WrapperEffect::Output(value.into())),
        _ => None,
    }
}

/// The words of an `rtk` call behind the options rtk documents before its subcommand.
fn rtk_subcommand(words: &[String]) -> Option<&[String]> {
    let (program, rest) = words.split_first()?;
    if program.rsplit('/').next() != Some("rtk") {
        return None;
    }
    let options = rest
        .iter()
        .take_while(|word| {
            matches!(word.as_str(), "--verbose" | "--skip-env")
                || word
                    .strip_prefix('-')
                    .is_some_and(|flags| !flags.is_empty() && flags.chars().all(|flag| flag == 'v'))
        })
        .count();
    Some(&rest[options..])
}

/// The Git argv that `rtk [known options] git ...` runs.
pub(crate) fn rtk_git(words: &[String]) -> Option<&[String]> {
    rtk_subcommand(words).filter(|rest| rest.first().is_some_and(|word| word == "git"))
}

/// Every Git argv that an `rtk` call may run: the one of [`rtk_git`], or behind an option rtk does
/// not document one for each later `git` word, because such an option may take a value. Use this
/// only to restrict a call.
pub(crate) fn possible_rtk_git(words: &[String]) -> Vec<&[String]> {
    let rest = rtk_subcommand(words).unwrap_or_default();
    let starts = if rest.first().is_some_and(|word| word.starts_with('-')) {
        rest.len()
    } else {
        rest.len().min(1)
    };
    (0..starts)
        .filter(|&start| rest[start] == "git")
        .map(|start| &rest[start..])
        .collect()
}

pub(crate) fn unwrap(words: &[String], options: UnwrapOptions) -> Unwrapped {
    let mut words: VecDeque<_> = words.iter().cloned().collect();
    let mut result = Unwrapped::default();
    while let Some(word) = words.front() {
        let name = word.rsplit('/').next().unwrap_or(word);
        if (name == "xargs" && options.stop_at_xargs) || (name == "eval" && options.stop_at_eval) {
            break;
        }
        if let (Some(variable), Some(separator)) = (words.get(1), words.get(2))
            && is_identifier(variable)
            && (matches!(name, "for" | "select") && separator == "do"
                || matches!(name, "for" | "foreach") && separator == "__gobby_loop_list__")
        {
            words.drain(..3);
            continue;
        }
        if let Some((key, value)) = assignment(word) {
            result
                .environment
                .push(EnvironmentChange::Assign(key.into(), value.into()));
            words.pop_front();
            continue;
        }
        if matches!(
            name,
            "!" | "{"
                | "then"
                | "do"
                | "else"
                | "elif"
                | "if"
                | "while"
                | "until"
                | "coproc"
                | "noglob"
                | "nocorrect"
        ) {
            words.pop_front();
            continue;
        }
        if name == "eval" {
            result.words = vec![
                "sh".into(),
                "-c".into(),
                words
                    .iter()
                    .skip(1)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
            ];
            return result;
        }
        if name == "rtk" {
            let Some(git) = rtk_git(words.make_contiguous()).map(<[String]>::to_vec) else {
                break;
            };
            words = git.into();
            continue;
        }
        let Some(values) = wrapper_values(name) else {
            break;
        };
        let name = name.to_owned();
        words.pop_front();
        if name == "xargs" {
            result.effects.push(WrapperEffect::Stdin);
        }
        while let Some(option) = words.front().filter(|word| word.starts_with('-')) {
            if option == "--" {
                words.pop_front();
                break;
            }
            if name == "command" && option.contains(['v', 'V'])
                || name == "env" && matches!(option.as_str(), "--help" | "--version")
            {
                return result;
            }
            let following = words.get(1).map(String::as_str);
            if name == "env"
                && let Some((source, count)) = env_split(option, following, &mut result.environment)
            {
                let Some(source) = source else {
                    return result;
                };
                let source = source.to_owned();
                words.drain(..count);
                match split_env_argv(&source) {
                    Ok(split) => {
                        for word in split.into_iter().rev() {
                            words.push_front(word);
                        }
                    }
                    Err(_) => {
                        words.push_front(source);
                        result.words = vec![
                            "sh".into(),
                            "-c".into(),
                            words.into_iter().collect::<Vec<_>>().join(" "),
                        ];
                        return result;
                    }
                }
                continue;
            }
            let flags = if name == "sudo" { SUDO_FLAGS } else { &[] };
            let count = option_word_count(option, values, true, flags);
            if let Some(effect) =
                path_effect(&name, option, following.unwrap_or("$UNRESOLVED"), values)
            {
                result.effects.push(effect);
            }
            words.drain(..count.min(words.len()));
        }
        if matches!(name.as_str(), "env" | "sudo") {
            for word in &words {
                result
                    .effects
                    .push(WrapperEffect::Environment(word.clone()));
                if !word.contains('=') {
                    break;
                }
            }
        }
        if name == "timeout" {
            words.pop_front();
        }
    }
    result.words = words.into_iter().collect();
    result
}
