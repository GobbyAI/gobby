//! Shell shapes accepted as Claude background output receipts. These commands are never run.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::normalize::pyre::py_str_isdigit;

const OPERATORS: &str = "();<>|&";
const EXPANSIONS: &str = "{}*?[~!";

static TAIL_COUNT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A\+?\d+\z").expect("tail count pattern"));
static TAIL_OPTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A-(?:\d+|[nc]\+?\d+|q)\z").expect("tail option pattern"));
static GREP_CONTEXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A-A\d+\z").expect("grep context pattern"));

pub(super) struct ReadShape {
    pub(super) path: String,
    pub(super) numbered: bool,
    pub(super) context: bool,
}

pub(super) fn read_shape(tool: &str, args: &Map<String, Value>) -> Option<ReadShape> {
    let words;
    let (path, numbered, context) = if tool == "read" {
        (args.get("file_path")?.as_str()?, false, false)
    } else if tool == "bash" {
        words = shell_words(args.get("command")?.as_str()?, true)?;
        if matches!(words.as_slice(), [rtk, read, ..] if rtk == "rtk" && read == "read") {
            (rtk_read_path(&words[2..])?, false, false)
        } else {
            match reader_command(&words) {
                [command, path] if command == "cat" => (path.as_str(), false, false),
                [command, args @ ..] if command == "tail" => (tail_path(args)?, false, false),
                [command, args @ ..] if command == "grep" => grep_shape(args)?,
                _ => return None,
            }
        }
    } else {
        return None;
    };
    Some(ReadShape {
        path: path.to_owned(),
        numbered,
        context,
    })
}

pub(super) fn monitor_path(command: &str) -> Option<String> {
    let words = shell_words(command, false)?;
    let pipe = words.iter().position(|word| word == "|")?;
    let left = reader_command(&words[..pipe]);
    let right = reader_command(&words[pipe + 1..]);
    match (left, right) {
        ([tail, flag, count, follow, path], [grep, mode, buffered, pattern])
            if tail == "tail"
                && flag == "-n"
                && count == "+1"
                && follow == "-f"
                && grep == "grep"
                && mode == "-E"
                && buffered == "--line-buffered"
                && !pattern.chars().all(|ch| OPERATORS.contains(ch)) =>
        {
            Some(path.clone())
        }
        _ => None,
    }
}

fn reader_command(words: &[String]) -> &[String] {
    let Some((tool, mut args)) = words.split_first() else {
        return words;
    };
    if tool != "rtk" {
        return words;
    }
    if matches!(args.first().map(String::as_str), Some("proxy" | "bypass")) {
        args = &args[1..];
    }
    if matches!(args.first().map(String::as_str), Some("--")) {
        args = &args[1..];
    }
    args
}

fn grep_shape(mut args: &[String]) -> Option<(&str, bool, bool)> {
    let mut numbered = false;
    let mut context = false;
    while let [option, rest @ ..] = args {
        if !option.starts_with('-') {
            break;
        }
        args = rest;
        match option.as_str() {
            "-n" => numbered = true,
            "-E" | "-F" => {}
            "-A" if rest.first().is_some_and(|count| py_str_isdigit(count)) => {
                context = true;
                args = &rest[1..];
            }
            option if GREP_CONTEXT.is_match(option) => context = true,
            _ => return None,
        }
    }
    match args {
        [pattern, path] if !pattern.starts_with('-') => Some((path, numbered, context)),
        _ => None,
    }
}

fn rtk_read_path(args: &[String]) -> Option<&str> {
    let mut words = args.iter().map(String::as_str);
    let mut path = None;
    let mut level = false;
    let mut tail = false;
    while let Some(word) = words.next() {
        let (option, explicit) = word
            .split_once('=')
            .map_or((word, None), |(a, b)| (a, Some(b)));
        match option {
            "--level" | "-l" if !level => {
                level = true;
                if explicit.or_else(|| words.next())? != "none" {
                    return None;
                }
            }
            "--tail-lines" if !tail => {
                tail = true;
                let count = explicit.or_else(|| words.next())?;
                if count.is_empty() || !count.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
            }
            _ if word.starts_with('-') || path.is_some() => return None,
            _ => path = Some(word),
        }
    }
    path
}

fn tail_path(args: &[String]) -> Option<&str> {
    let (path, mut options) = args.split_last()?;
    while let [option, rest @ ..] = options {
        if matches!(option.as_str(), "-n" | "-c")
            && rest.first().is_some_and(|count| TAIL_COUNT.is_match(count))
        {
            options = &rest[1..];
        } else if TAIL_OPTION.is_match(option) {
            options = rest;
        } else {
            return None;
        }
    }
    (!path.starts_with('-') && !path.chars().all(|ch| OPERATORS.contains(ch)))
        .then_some(path.as_str())
}

fn shell_words(command: &str, posix: bool) -> Option<Vec<String>> {
    let command = command.trim_end_matches('\n');
    if command.contains(['\n', '$', '`']) || expands(command) {
        return None;
    }
    let mut chars = command.chars().peekable();
    let mut words = Vec::new();
    while let Some(first) = chars.next() {
        match first {
            ' ' | '\t' => continue,
            ch if OPERATORS.contains(ch) => {
                let mut punctuation = String::from(ch);
                while chars.peek().is_some_and(|&ch| OPERATORS.contains(ch)) {
                    punctuation.push(chars.next()?);
                }
                words.push(punctuation);
            }
            '\'' | '"' if !posix => {
                let mut quoted = String::from(first);
                loop {
                    let ch = chars.next()?;
                    quoted.push(ch);
                    if ch == first {
                        break;
                    }
                }
                words.push(quoted);
            }
            _ => {
                let mut word = String::new();
                let mut current = first;
                loop {
                    match current {
                        '\\' if posix => word.push(chars.next()?),
                        '\'' | '"' if posix => loop {
                            let ch = chars.next()?;
                            if ch == current {
                                break;
                            }
                            if ch == '\\' && current == '"' {
                                let escaped = chars.next()?;
                                if !matches!(escaped, '\\' | '"') {
                                    word.push(ch);
                                }
                                word.push(escaped);
                            } else {
                                word.push(ch);
                            }
                        },
                        ch => word.push(ch),
                    }
                    match chars.peek() {
                        Some(&ch) if !matches!(ch, ' ' | '\t') && !OPERATORS.contains(ch) => {
                            current = chars.next()?;
                        }
                        _ => break,
                    }
                }
                words.push(word);
            }
        }
    }
    Some(words)
}

fn expands(command: &str) -> bool {
    let mut quote = None;
    let mut chars = command.chars();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('\''), _) => {}
            (_, '\\') => {
                chars.next();
            }
            (None, '\'' | '"') => quote = Some(ch),
            (None, ch) if EXPANSIONS.contains(ch) => return true,
            _ => {}
        }
    }
    false
}
