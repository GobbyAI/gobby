use std::collections::BTreeMap;
use std::sync::LazyLock;

use gobby_runtime::classifier::shlex::parse_shell_command;
use regex::Regex;
use serde_json::Value;

use crate::normalize::words::rtk_git;
use crate::normalize::{
    ShellDialect, ShellParseError, contains_unexpanded_shell_reference, opens_ansi_c_quote,
    scan_shell_command,
};

const RAW_SHELL_METACHARACTERS: &str = ";|&<>$`\\*?[]{}()\n\r";
const GIT_GLOBAL_FLAGS: &[&str] = &["--no-pager", "--paginate", "-p", "--no-optional-locks"];
const COMMIT_LONG_VALUE_OPTIONS: &[&str] = &[
    "--message",
    "--file",
    "--reuse-message",
    "--reedit-message",
    "--template",
    "--author",
    "--date",
    "--cleanup",
    "--fixup",
    "--squash",
    "--trailer",
];
const COMMIT_LONG_FLAGS: &[&str] = &[
    "--all",
    "--include",
    "--only",
    "--no-verify",
    "--verify",
    "--signoff",
    "--no-signoff",
    "--quiet",
    "--verbose",
    "--edit",
    "--no-edit",
    "--null",
    "--gpg-sign",
    "--no-gpg-sign",
    "--untracked-files",
    "--allow-empty",
    "--allow-empty-message",
    "--no-post-rewrite",
    "--reset-author",
    "--dry-run",
    "--short",
    "--long",
    "--branch",
    "--no-branch",
    "--porcelain",
    "--status",
    "--no-status",
];
const FAST_FORWARD_FLAGS: &[&str] = &["--ff-only", "--quiet", "-q", "--no-edit", "--"];

#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub(super) struct CommitScope {
    pub(super) pathspecs: Vec<String>,
    pub(super) chdir: Option<String>,
    pub(super) all_tracked: bool,
    pub(super) include_staged: bool,
    pub(super) added_paths: Vec<String>,
}

pub(super) fn parse_commit_scope(command: &Value) -> Option<CommitScope> {
    let command = command
        .as_str()
        .filter(|command| !command.trim().is_empty())?;
    if has_scope_changing_expansion(command).ok()? {
        return None;
    }

    let parsed = parse_shell_command(command);
    let (tokens, wrapper_chdir, added_paths) = match parsed.segments.as_slice() {
        [tokens] => (tokens, None, Vec::new()),
        [prior @ .., commit]
            if parsed.segments.len() == parsed.operators.len() + 1
                && parsed.operators.iter().all(|operator| operator == "&&") =>
        {
            (commit, None, chained_add_paths(prior)?)
        }
        [cd, commit, tail] if parsed.operators == ["&&", "|"] => {
            (commit, Some(cd_tail_chdir(command, cd, tail)?), Vec::new())
        }
        _ => return None,
    };

    let (args, git_chdir) = parse_git_global_options(git_arguments(tokens)?, "commit")?;
    if wrapper_chdir.is_some() && git_chdir.is_some() {
        return None;
    }
    let mut scope = parse_commit_arguments(
        args,
        wrapper_chdir.filter(|path| !path.is_empty()).or(git_chdir),
    )?;
    // An earlier add is predictable only when this commit records literal paths
    // from the same checkout without including the rest of the staged set.
    if !added_paths.is_empty()
        && (git_chdir.is_some() || scope.pathspecs.is_empty() || scope.include_staged)
    {
        return None;
    }
    scope.added_paths = added_paths;
    Some(scope)
}

pub(super) fn parse_fast_forward(command: &Value) -> Option<(String, Option<String>)> {
    let command = command.as_str().filter(|command| !command.is_empty())?;
    if command
        .chars()
        .any(|character| RAW_SHELL_METACHARACTERS.contains(character))
    {
        return None;
    }
    let parsed = parse_shell_command(command);
    let [tokens] = parsed.segments.as_slice() else {
        return None;
    };
    if !parsed.operators.is_empty() {
        return None;
    }
    let (args, chdir) = parse_git_global_options(git_arguments(tokens)?, "merge")?;
    if !args.iter().any(|token| token == "--ff-only") {
        return None;
    }
    let mut targets = args
        .iter()
        .filter(|token| !FAST_FORWARD_FLAGS.contains(&token.as_str()));
    let target = targets.next()?;
    if targets.next().is_some() || target.starts_with(['-', '~']) {
        return None;
    }
    Some((target.clone(), chdir.map(str::to_owned)))
}

fn git_arguments(tokens: &[String]) -> Option<&[String]> {
    let (program, args) = rtk_git(tokens).unwrap_or(tokens).split_first()?;
    (program.rsplit('/').next() == Some("git")).then_some(args)
}

fn parse_git_global_options<'a>(
    mut tokens: &'a [String],
    subcommand: &str,
) -> Option<(&'a [String], Option<&'a str>)> {
    let mut chdir = None;
    while let Some((token, remaining)) = tokens.split_first() {
        if token == subcommand {
            return Some((remaining, chdir));
        }
        if token == "-C" && chdir.is_none() {
            let (path, rest) = remaining.split_first()?;
            if unresolved_shell_path(path) {
                return None;
            }
            chdir = Some(path.as_str());
            tokens = rest;
        } else if GIT_GLOBAL_FLAGS.contains(&token.as_str()) {
            tokens = remaining;
        } else {
            return None;
        }
    }
    None
}

fn cd_tail_chdir<'a>(command: &str, cd: &'a [String], tail: &[String]) -> Option<&'a str> {
    static WRAPPER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)\A\s*(.*?)\s+2>&1\s*\|\s*tail\s+-20\s*\z")
            .expect("cd and tail wrapper pattern")
    });
    let prefix = WRAPPER.captures(command)?.get(1)?.as_str();
    if prefix.matches("&&").count() != 1
        || prefix
            .replace("&&", "")
            .chars()
            .any(|character| RAW_SHELL_METACHARACTERS.contains(character))
    {
        return None;
    }
    let [program, path] = cd else {
        return None;
    };
    (program == "cd" && !path.starts_with(['-', '~']) && tail == ["tail", "-20"])
        .then_some(path)
        .map(String::as_str)
}

fn chained_add_paths(segments: &[Vec<String>]) -> Option<Vec<String>> {
    let mut paths = Vec::new();
    for segment in segments {
        let [program, operation, operands @ ..] = rtk_git(segment).unwrap_or(segment) else {
            return None;
        };
        if program != "git" || operation != "add" {
            return None;
        }
        let operands = match operands {
            [separator, rest @ ..] if separator == "--" => rest,
            _ => operands,
        };
        if operands.is_empty()
            || operands.iter().any(|operand| {
                operand.starts_with(['-', ':'])
                    || operand.contains(['*', '?', '[', '$', '`', '\\'])
                    || unresolved_shell_path(operand)
            })
        {
            return None;
        }
        paths.extend_from_slice(operands);
    }
    Some(paths)
}

fn unresolved_shell_path(path: &str) -> bool {
    contains_unexpanded_shell_reference(path) || path.starts_with('~') || path.contains(['{', '}'])
}

#[derive(Default)]
struct CommitFlags {
    all_tracked: bool,
    include_staged: bool,
}

fn parse_commit_arguments(tokens: &[String], chdir: Option<&str>) -> Option<CommitScope> {
    let mut args = tokens.iter().map(String::as_str);
    let mut pathspecs = Vec::new();
    let mut flags = CommitFlags::default();
    let mut end_of_options = false;
    while let Some(token) = args.next() {
        if end_of_options || token == "-" || !token.starts_with('-') {
            if unresolved_shell_path(token) {
                return None;
            }
            pathspecs.push(token.to_owned());
        } else if token == "--" {
            end_of_options = true;
        } else if token.starts_with("--") {
            let attached = token.split_once('=');
            let name = attached.map_or(token, |(name, _)| name);
            if COMMIT_LONG_VALUE_OPTIONS.contains(&name) {
                if attached.is_none() {
                    // Python still reports the scope when a final value is missing.
                    let _ = args.next();
                }
            } else if attached.is_some() || !COMMIT_LONG_FLAGS.contains(&name) {
                // Indeterminate and unknown options both decline to report a scope.
                return None;
            } else {
                flags.all_tracked |= name == "--all";
                flags.include_staged |= name == "--include";
            }
        } else if read_short_cluster(token, &mut flags)? {
            let _ = args.next();
        }
    }
    if flags.all_tracked && (!pathspecs.is_empty() || flags.include_staged) {
        return None;
    }
    Some(CommitScope {
        include_staged: flags.include_staged && !pathspecs.is_empty(),
        pathspecs,
        chdir: chdir.map(str::to_owned),
        all_tracked: flags.all_tracked,
        added_paths: Vec::new(),
    })
}

/// Whether a short option cluster consumes the following token.
fn read_short_cluster(token: &str, flags: &mut CommitFlags) -> Option<bool> {
    let mut letters = token[1..].chars().peekable();
    while let Some(letter) = letters.next() {
        match letter {
            'a' => flags.all_tracked = true,
            'i' => flags.include_staged = true,
            'm' | 'F' | 'C' | 'c' | 't' => return Some(letters.peek().is_none()),
            'S' | 'u' => return Some(false),
            'o' | 'n' | 's' | 'q' | 'v' | 'e' | 'z' => {}
            _ => return None,
        }
    }
    Some(false)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Quote {
    Single,
    Double,
    AnsiC,
}

fn has_scope_changing_expansion(command: &str) -> Result<bool, ShellParseError> {
    let text = command.replace("\\\n", "");
    let heredocs: BTreeMap<_, _> = if text.contains("<<") {
        scan_shell_command(&text, ShellDialect::Bash)?
            .heredocs
            .into_iter()
            .map(|body| (body.start, body))
            .collect()
    } else {
        BTreeMap::new()
    };
    let text = text.chars().collect::<Vec<_>>();
    let mut quote = None;
    let mut index = 0;
    while let Some(&character) = text.get(index) {
        if let Some(body) = heredocs.get(&index) {
            if !body.quoted || !body.terminated {
                return Ok(true);
            }
            index = body.end;
            continue;
        }
        if character == '\\' && quote != Some(Quote::Single) {
            index += 2;
            continue;
        }
        if quote.is_none() && opens_ansi_c_quote(&text, index)? {
            quote = Some(Quote::AnsiC);
            index += 2;
            continue;
        }
        if matches!(quote, None | Some(Quote::Double))
            && matches!(text[index..], ['`', ..] | ['$' | '<' | '>', '(', ..])
        {
            return Ok(true);
        }
        quote = match (character, quote) {
            ('\'', None) => Some(Quote::Single),
            ('"', None) => Some(Quote::Double),
            ('\'', Some(Quote::Single | Quote::AnsiC)) | ('"', Some(Quote::Double)) => None,
            _ => quote,
        };
        index += 1;
    }
    Ok(false)
}

#[cfg(test)]
#[path = "commit_scope_tests.rs"]
mod tests;
