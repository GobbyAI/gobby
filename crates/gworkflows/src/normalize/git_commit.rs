//! Collect Git commit invocations and their literal checkout and path selection.

use super::cwd::literal_cd_target;
use super::env::strip_shell_wrappers;
use super::git::{git_selector_name, git_selector_setup};
use super::paths::{join, normpath, pure_path};
use super::pyre::{py_strip, py_word_char};
use super::segments::split_shell_segments;
use super::shell::{
    ShellDialect, ShellParseError, ShellToken, contains_unexpanded_shell_reference,
    scan_shell_command, strip_redirections,
};
use super::syntax::providers::prepare;

/// hooks/_normalization_shell.py:73.
const MAX_SUBSTITUTION_DEPTH: usize = 24;
/// git_commit_parsing.py:25-32.
const GIT_GLOBAL_OPTIONS_WITH_VALUE: [&str; 6] = [
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--exec-path",
];
/// git_commit_parsing.py:302.
const NESTED_SHELLS: [&str; 5] = ["bash", "sh", "zsh", "dash", "ksh"];

const SHELL_KEYWORDS: &[&str] = &[
    "if", "then", "elif", "else", "fi", "while", "until", "do", "done", "for", "case", "esac",
    "select", "function",
];
const COMMIT_VALUE_OPTIONS: &[&str] = &[
    "--message",
    "--file",
    "--reuse-message",
    "--reedit-message",
    "--author",
    "--date",
    "--fixup",
    "--squash",
    "--template",
    "--cleanup",
    "--trailer",
];
const COMMIT_FLAGS: &[&str] = &[
    "--only",
    "--amend",
    "--no-edit",
    "--edit",
    "--allow-empty",
    "--allow-empty-message",
    "--no-verify",
    "--quiet",
    "--verbose",
    "--signoff",
    "--no-signoff",
    "--reset-author",
    "--no-post-rewrite",
    "--status",
    "--no-status",
    "--no-gpg-sign",
    "--dry-run",
    "--short",
    "--branch",
    "--porcelain",
    "--long",
    "--null",
];

/// A shell segment that may run a Git commit, with its literal checkout and path selection.
#[derive(Debug, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub(crate) struct GitCommitInvocation {
    pub(crate) pathspecs: Vec<String>,
    pub(crate) chdir: Option<String>,
    pub(crate) work_tree: Option<String>,
    pub(crate) root_options: Vec<String>,
    pub(crate) cwd_unverified: bool,
    pub(crate) include_staged: bool,
    pub(crate) all_tracked: bool,
}

pub(crate) fn has_git_commit_invocation(command: &str) -> bool {
    !parse_git_commit_invocations(command).is_empty()
}

pub(crate) fn parse_git_commit_invocations(command: &str) -> Vec<GitCommitInvocation> {
    parse_invocations(command, 0)
}

pub(crate) fn resolve_commit_inspect_cwd(
    chdir: Option<&str>,
    work_tree: Option<&str>,
    event_cwd: Option<&str>,
    project_path: &str,
) -> String {
    let base = event_cwd
        .filter(|cwd| !cwd.is_empty())
        .unwrap_or(project_path);
    let path = [chdir, work_tree]
        .into_iter()
        .flatten()
        .filter(|path| !path.is_empty())
        .fold(base.to_owned(), |cwd, path| join(&cwd, path));
    normpath(&path)
}

fn unverified_invocation() -> GitCommitInvocation {
    GitCommitInvocation {
        cwd_unverified: true,
        ..GitCommitInvocation::default()
    }
}

fn parse_invocations(command: &str, depth: usize) -> Vec<GitCommitInvocation> {
    if depth > MAX_SUBSTITUTION_DEPTH {
        return vec![unverified_invocation()];
    }
    if py_strip(command).is_empty() {
        return Vec::new();
    }
    let Ok((expansions, tokens)) = scan(command, depth) else {
        return unparsed_may_commit(command)
            .then(unverified_invocation)
            .into_iter()
            .collect();
    };
    let mut invocations = Vec::new();
    if expansions
        .iter()
        .any(|text| !parse_invocations(text, depth + 1).is_empty())
    {
        invocations.push(unverified_invocation());
    }

    let mut shell_chdir: Option<String> = None;
    let mut conditional_chdir = false;
    let mut cwd_unverified = false;
    let mut selector_set = false;
    let segments = split_shell_segments(&without_shell_comments(tokens));
    for (segment_index, segment) in segments.iter().enumerate() {
        let values: Vec<String> =
            strip_redirections(&strip_redirections(&segment.tokens, false), true)
                .into_iter()
                .map(|token| token.value)
                .collect();
        let Some(first) = values.first() else {
            continue;
        };
        let before = segment.separator_before.as_deref();
        let after = segments
            .get(segment_index + 1)
            .and_then(|next| next.separator_before.as_deref());
        selector_set |= git_selector_setup(&values, &strip_shell_wrappers(&values));
        cwd_unverified |= (conditional_chdir && before != Some("&&"))
            || (shell_chdir.as_ref().is_some_and(|cwd| !cwd.is_empty())
                && matches!(before, Some("||" | "&")))
            || unmodeled_navigation(&segment.tokens);
        if nested_shell_texts(&segment.tokens)
            .iter()
            .any(|text| !parse_invocations(text, depth + 1).is_empty())
        {
            invocations.push(unverified_invocation());
        }
        if first == "cd" {
            if before != Some("|") && !matches!(after, Some("|" | "&")) {
                match literal_cd_target(&values).filter(|path| !unproven_commit_path(path)) {
                    Some(path) if before != Some("||") => {
                        shell_chdir = Some(join_chdir(shell_chdir.as_deref(), &path));
                        conditional_chdir |= before == Some("&&");
                    }
                    _ => cwd_unverified = true,
                }
            }
            continue;
        }
        if let Some(invocation) = segment_invocation(
            &values,
            shell_chdir.as_deref(),
            cwd_unverified || selector_set,
        ) {
            invocations.push(invocation);
        }
    }
    invocations
}

fn segment_invocation(
    values: &[String],
    shell_chdir: Option<&str>,
    cwd_unverified: bool,
) -> Option<GitCommitInvocation> {
    for (index, token) in values.iter().enumerate() {
        if !is_git_word(token) {
            continue;
        }
        let (commit_index, mut roots) = read_git_global_options(values, index + 1);
        if values.get(commit_index).map(String::as_str) != Some("commit") {
            continue;
        }
        let mut invocation = commit_arguments(&values[commit_index + 1..]);
        if let Some(shell_chdir) = shell_chdir.filter(|path| !path.is_empty()) {
            roots
                .root_options
                .splice(0..0, ["-C".into(), shell_chdir.into()]);
            roots.chdir = Some(
                match roots.chdir.as_deref().filter(|path| !path.is_empty()) {
                    Some(chdir) => join_chdir(Some(shell_chdir), chdir),
                    None => shell_chdir.into(),
                },
            );
        }
        let options = &values[index + 1..commit_index];
        invocation.cwd_unverified |= cwd_unverified
            || options.iter().any(|word| word == "--icase-pathspecs")
            || values[..index].iter().any(|word| git_selector_name(word))
            || config_selector_option(options)
            || invocation.pathspecs.iter().any(|path| {
                path.starts_with(':') || path.contains(['*', '?', '[', ']', '{', '}', '\\'])
            })
            || roots
                .chdir
                .iter()
                .chain(&roots.work_tree)
                .chain(&roots.root_options)
                .chain(&invocation.pathspecs)
                .any(|path| unproven_commit_path(path));
        invocation.chdir = roots.chdir;
        invocation.work_tree = roots.work_tree;
        invocation.root_options = roots.root_options;
        return Some(invocation);
    }
    None
}

fn unmodeled_navigation(tokens: &[ShellToken]) -> bool {
    let values: Vec<String> = tokens.iter().map(|token| token.value.clone()).collect();
    let head = strip_shell_wrappers(&values);
    if values.first().is_some_and(|word| {
        SHELL_KEYWORDS.contains(&word.as_str()) || matches!(word.as_str(), "pushd" | "popd")
    }) || head
        .first()
        .is_some_and(|word| matches!(word.as_str(), "eval" | "source" | "."))
    {
        return true;
    }
    if tokens.iter().enumerate().any(|(position, token)| {
        let value = token.value.as_str();
        value.starts_with("CDPATH=")
            || (position != 0 && matches!(value, "cd" | "pushd" | "popd"))
            || (!token.quoted
                && (matches!(value, "{" | "}" | "__gobby_expansion__")
                    || value.contains(['(', ')', '\x60'])
                    || value.starts_with("__gobby_group_")
                    || value.starts_with("__gobby_process_")))
    }) {
        return true;
    }
    let git_index = values
        .iter()
        .position(|word| is_git_word(word))
        .unwrap_or(values.len());
    let head = &values[..git_index];
    head.iter().any(|word| basename(word) == "env")
        && head
            .iter()
            .any(|word| word.starts_with("-C") || word.starts_with("--chdir"))
}

fn config_selector_option(options: &[String]) -> bool {
    options.iter().enumerate().any(|(index, word)| {
        let value = if word == "-c" {
            options.get(index + 1).map(String::as_str)
        } else {
            word.strip_prefix("-c")
                .or_else(|| word.strip_prefix("--config-env="))
        };
        value.is_some_and(|value| {
            value
                .split('=')
                .next()
                .is_some_and(|key| key.to_lowercase() == "core.worktree")
                || git_selector_name(value)
        })
    })
}

fn unproven_commit_path(path: &str) -> bool {
    contains_unexpanded_shell_reference(path)
        || path.starts_with('~')
        || ["__gobby_expansion__", "__gobby_group_", "__gobby_process_"]
            .iter()
            .any(|marker| path.contains(marker))
}

fn join_chdir(current: Option<&str>, next: &str) -> String {
    match current.filter(|path| !path.is_empty()) {
        Some(current) if !next.starts_with('/') => pure_path(&join(current, next)),
        _ => next.to_owned(),
    }
}

#[derive(Default)]
struct GitRootOptions {
    chdir: Option<String>,
    work_tree: Option<String>,
    root_options: Vec<String>,
}

fn read_git_global_options(tokens: &[String], mut index: usize) -> (usize, GitRootOptions) {
    let mut roots = GitRootOptions::default();
    while let Some(token) = tokens.get(index).map(String::as_str) {
        if token == "--" {
            return (index + 1, roots);
        }
        if GIT_GLOBAL_OPTIONS_WITH_VALUE.contains(&token) {
            if let Some(value) = tokens.get(index + 1) {
                match token {
                    "-C" => roots.chdir = Some(join_chdir(roots.chdir.as_deref(), value)),
                    "--work-tree" => roots.work_tree = Some(value.clone()),
                    _ => {}
                }
                if matches!(token, "-C" | "--work-tree" | "--git-dir") {
                    roots
                        .root_options
                        .extend_from_slice(&tokens[index..=index + 1]);
                }
            }
            index += 2;
        } else if token.starts_with('-') {
            if let Some((name, value)) = token.split_once('=') {
                match name {
                    "-C" => roots.chdir = Some(join_chdir(roots.chdir.as_deref(), value)),
                    "--work-tree" => roots.work_tree = Some(value.into()),
                    _ => {}
                }
                if matches!(name, "-C" | "--work-tree" | "--git-dir") {
                    roots.root_options.push(token.into());
                }
            }
            index += 1;
        } else {
            break;
        }
    }
    (index, roots)
}

fn commit_arguments(tokens: &[String]) -> GitCommitInvocation {
    let mut invocation = GitCommitInvocation::default();
    let mut remaining = tokens.iter();
    while let Some(token) = remaining.next() {
        if token == "--" {
            invocation.pathspecs.extend(remaining.cloned());
            break;
        }
        if token == "-" || !token.starts_with('-') {
            invocation.pathspecs.push(token.clone());
        } else if token.starts_with("--") {
            let (name, attached) = token
                .split_once('=')
                .map_or((token.as_str(), false), |(name, _)| (name, true));
            if COMMIT_VALUE_OPTIONS.contains(&name) {
                invocation.cwd_unverified |= !attached && remaining.next().is_none();
            } else if !matches!(name, "--gpg-sign" | "--untracked-files") {
                match (name, attached) {
                    ("--all", false) => invocation.all_tracked = true,
                    ("--include", false) => invocation.include_staged = true,
                    (flag, false) if COMMIT_FLAGS.contains(&flag) => {}
                    _ => invocation.cwd_unverified = true,
                }
            }
        } else {
            let mut flags = token[1..].chars().peekable();
            while let Some(flag) = flags.next() {
                match flag {
                    'm' | 'F' | 'C' | 'c' | 't' => {
                        invocation.cwd_unverified |=
                            flags.peek().is_none() && remaining.next().is_none();
                        break;
                    }
                    'S' | 'u' => break,
                    'a' => invocation.all_tracked = true,
                    'i' => invocation.include_staged = true,
                    'o' | 'q' | 'v' | 'n' | 's' | 'e' | 'z' => {}
                    _ => invocation.cwd_unverified = true,
                }
            }
        }
    }
    invocation
}

/// The `try` body of git_commit_parsing.py:62-69: the prepared command's tokens, and the
/// substitution texts of the command and of its unquoted heredocs.
fn scan(command: &str, depth: usize) -> Result<(Vec<String>, Vec<ShellToken>), ShellParseError> {
    let (prepared, mut expansions) = prepare(command, depth, false)?;
    let scan = scan_shell_command(&prepared, ShellDialect::Bash)?;
    for heredoc in scan.heredocs.iter().filter(|heredoc| !heredoc.quoted) {
        expansions.extend(prepare(&heredoc.text, depth, true)?.1);
    }
    Ok((expansions, scan.tokens))
}

/// The `except ValueError` fallback (git_commit_parsing.py:70-84): with quotes, backslashes
/// and line continuations removed, a standalone `git` word, or any `$` or backtick in the raw
/// command, may run a commit.
fn unparsed_may_commit(command: &str) -> bool {
    if command.contains(['$', '`']) {
        return true;
    }
    let words: String = command
        .replace("\\\n", "")
        .chars()
        .filter(|ch| !matches!(ch, '\\' | '\'' | '"'))
        .collect();
    has_standalone_git(&words)
}

/// `re.search(r"(?<![\w.-])git(?![\w.-])", text)`.
fn has_standalone_git(text: &str) -> bool {
    let joined = |ch: char| py_word_char(ch) || ch == '.' || ch == '-';
    text.match_indices("git").any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + 3..].chars().next();
        !before.is_some_and(joined) && !after.is_some_and(joined)
    })
}

/// `_without_shell_comments` (git_commit_parsing.py:307-317).
fn without_shell_comments(tokens: Vec<ShellToken>) -> Vec<ShellToken> {
    let mut kept = Vec::with_capacity(tokens.len());
    let mut in_comment = false;
    for token in tokens {
        if in_comment && (token.value != "\n" || token.quoted) {
            continue;
        }
        in_comment = !token.quoted && token.value.starts_with('#');
        if !in_comment {
            kept.push(token);
        }
    }
    kept
}

fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// `_is_git_word` (git_commit_parsing.py:320-322): the text after the last `(`, `{` or
/// backtick, then after the last `/`, is `git`.
fn is_git_word(token: &str) -> bool {
    let command = token.rsplit(['(', '{', '`']).next().unwrap_or(token);
    basename(command) == "git"
}

/// `_SHELL_C_FLAG.fullmatch(word)` (git_commit_parsing.py:303).
fn is_shell_c_flag(word: &str) -> bool {
    word.strip_prefix('-').is_some_and(|letters| {
        letters.chars().all(|ch| ch.is_ascii_alphabetic()) && letters.contains('c')
    })
}

/// `_nested_shell_texts` (git_commit_parsing.py:366-380).
fn nested_shell_texts(tokens: &[ShellToken]) -> Vec<String> {
    let values: Vec<&str> = tokens.iter().map(|token| token.value.as_str()).collect();
    for (index, value) in values.iter().enumerate() {
        let name = basename(value);
        if name == "eval"
            || (NESTED_SHELLS.contains(&name)
                && values[index + 1..]
                    .iter()
                    .any(|later| is_shell_c_flag(later)))
        {
            return values[index + 1..]
                .iter()
                .map(|value| (*value).to_owned())
                .collect();
        }
    }
    Vec::new()
}

#[cfg(test)]
#[path = "git_commit_invocation_tests.rs"]
mod tests;
