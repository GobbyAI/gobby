//! Whether `parse_git_commit_invocations` (workflows/git_commit_parsing.py:52-188) finds any
//! Git commit invocation in one shell command.
//!
//! Only the emptiness of the parse is ported. The path, chdir, work-tree and verification
//! fields of each invocation never decide whether the tuple is empty, so they are not built.
//! Every branch that appends an invocation is kept: the depth limit, the unparseable-command
//! fallback, substitution and heredoc expansions, nested shell texts, and a Git word whose
//! first non-global-option argument is `commit`.

use super::pyre::{py_strip, py_word_char};
use super::segments::split_shell_segments;
use super::shell::{
    ShellDialect, ShellParseError, ShellToken, scan_shell_command, strip_redirections,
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

pub(crate) fn parse_git_commit_invocations(command: &str) -> Vec<GitCommitInvocation> {
    if parses_commit(command, 0) {
        vec![GitCommitInvocation::default()]
    } else {
        Vec::new()
    }
}

#[allow(
    dead_code,
    reason = "the staged-ownership producer consumes this helper"
)]
pub(crate) fn resolve_commit_inspect_cwd(
    _chdir: Option<&str>,
    _work_tree: Option<&str>,
    _event_cwd: Option<&str>,
    project_path: &str,
) -> String {
    project_path.into()
}

/// `bool(parse_git_commit_invocations(command))`.
pub(crate) fn has_git_commit_invocation(command: &str) -> bool {
    !parse_git_commit_invocations(command).is_empty()
}

/// `bool(_parse_git_commit_invocations(command, depth))` (git_commit_parsing.py:57-188).
fn parses_commit(command: &str, depth: usize) -> bool {
    if depth > MAX_SUBSTITUTION_DEPTH {
        return true;
    }
    if py_strip(command).is_empty() {
        return false;
    }
    let Ok((expansions, tokens)) = scan(command, depth) else {
        return unparsed_may_commit(command);
    };
    if expansions.iter().any(|text| parses_commit(text, depth + 1)) {
        return true;
    }
    for segment in split_shell_segments(&without_shell_comments(tokens)) {
        let values: Vec<String> =
            strip_redirections(&strip_redirections(&segment.tokens, false), true)
                .into_iter()
                .map(|token| token.value)
                .collect();
        let Some(first) = values.first() else {
            continue;
        };
        if nested_shell_texts(&segment.tokens)
            .iter()
            .any(|text| parses_commit(text, depth + 1))
        {
            return true;
        }
        if first == "cd" {
            continue;
        }
        for (index, token) in values.iter().enumerate() {
            if !is_git_word(token) {
                continue;
            }
            let commit_index = skip_git_global_options(&values, index + 1);
            if values.get(commit_index).map(String::as_str) == Some("commit") {
                return true;
            }
        }
    }
    false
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

/// The index `_skip_git_global_options` (git_commit_parsing.py:383-427) returns.
fn skip_git_global_options(tokens: &[String], mut index: usize) -> usize {
    while let Some(token) = tokens.get(index) {
        let token = token.as_str();
        if token == "--" {
            return index + 1;
        }
        if GIT_GLOBAL_OPTIONS_WITH_VALUE.contains(&token) {
            // `-C` and `--work-tree` with a value, and every other valued option, skip two.
            index += 2;
            continue;
        }
        if token.starts_with('-') {
            // `-C=`, `--work-tree=`, `--opt=value` and every bare flag skip one.
            index += 1;
            continue;
        }
        return index;
    }
    index
}

#[cfg(test)]
#[path = "git_commit_invocation_tests.rs"]
mod tests;
