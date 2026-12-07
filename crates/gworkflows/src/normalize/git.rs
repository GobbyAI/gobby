//! Git command operands and repository selection (`_normalization_git.py`).

pub(crate) mod apply;
mod mutation;
pub(crate) mod rewrite;

pub(crate) use mutation::classify_git_mutation;
#[cfg(test)]
pub(crate) use mutation::positional_checkout_is_path;

use super::commands::shell_command_name;
use super::env::{UNRESOLVED_DIRECTORY, strip_shell_wrappers};
use super::navigation::Navigation;
use super::operands::{
    grep_is_recursive, search_command_paths, search_has_pattern_option,
    shell_positional_args_after,
};
use super::paths::rebase_shell_path;
use super::segments::{SegmentKind, ShellSegmentMetadata, split_shell_segments};
use super::shell::{
    ShellDialect, contains_unexpanded_shell_reference, looks_path_target, scan_shell_command,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::Path;

const GIT_SELECTOR_ENV_VARS: [&str; 10] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_ICASE_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_LITERAL_PATHSPECS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
];

const READ_ONLY_OPERATIONS: [&str; 26] = [
    "annotate",
    "blame",
    "cat-file",
    "check-attr",
    "check-ignore",
    "check-mailmap",
    "count-objects",
    "describe",
    "diff",
    "diff-files",
    "diff-index",
    "diff-tree",
    "for-each-ref",
    "grep",
    "log",
    "ls-files",
    "ls-remote",
    "ls-tree",
    "merge-base",
    "name-rev",
    "rev-list",
    "rev-parse",
    "show",
    "show-branch",
    "show-ref",
    "status",
];

fn set(words: &[&str]) -> BTreeSet<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

/// `name.removesuffix("+")` of `word.split("=", 1)[0]`.
fn assignment_name(word: &str) -> &str {
    let name = word.split_once('=').map_or(word, |(name, _)| name);
    name.strip_suffix('+').unwrap_or(name)
}

/// Classify rg/grep/git grep, naming an implicit search root the shell did not prove.
pub(crate) fn classify_search_segment(
    cmd: &str,
    parts: &[String],
    cwd: Option<&str>,
    base_cwd: Option<&Path>,
    shell_stdin: bool,
    navigation: &mut dyn Navigation,
) -> ShellSegmentMetadata {
    let mut search_cwd = cwd.map(str::to_owned);
    let mut unknown = false;
    let git_parts;
    let mut parts = parts;
    if cmd == "git" {
        let (command, git_cwd, git_unknown) = git_command_parts(parts, cwd, base_cwd);
        if command.get(1).map(String::as_str) != Some("grep") {
            return ShellSegmentMetadata::new(SegmentKind::Execute);
        }
        git_parts = command;
        parts = &git_parts;
        search_cwd = git_cwd;
        unknown = git_unknown;
    }
    let mut paths = navigation.rebase_paths(
        &search_command_paths(cmd, parts),
        search_cwd.as_deref(),
    );
    let implicit_root = cmd == "git"
        || (cmd == "rg" && (!shell_stdin || parts[1..].iter().any(|word| word == "--files")))
        || (cmd == "grep" && grep_is_recursive(parts));
    let search_cwd = search_cwd.unwrap_or_default();
    if unknown || (implicit_root && paths.is_empty() && search_cwd.starts_with(UNRESOLVED_DIRECTORY))
    {
        paths = vec![UNRESOLVED_DIRECTORY.to_owned()];
    } else if implicit_root && paths.is_empty() && !search_cwd.is_empty() {
        // Preserve the implicit root after cd or an invocation wrapper.
        paths = vec![search_cwd.clone()];
    }
    let mut extra = navigation.search(&paths);
    if shell_stdin && paths.is_empty() && !implicit_root {
        // Stdin has no filesystem root, but scope still follows the shell's cwd.
        let scope = if search_cwd.is_empty() {
            base_cwd.map_or_else(|| ".".to_owned(), |base| base.to_string_lossy().into_owned())
        } else {
            search_cwd
        };
        extra.insert(
            "_canonical_code_navigation_scope_paths".into(),
            Value::Array(vec![Value::String(scope)]),
        );
    }
    if cmd == "git" && git_grep_is_revision_scoped(parts) {
        extra.insert("canonical_search_revision_scoped".into(), Value::Bool(true));
    }
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Search);
    metadata.paths = paths;
    metadata.extra = Some(extra);
    metadata
}

/// Recognize selectors and names whose expansion cannot be proven harmless.
pub(crate) fn git_selector_name(word: &str) -> bool {
    let name = assignment_name(word);
    GIT_SELECTOR_ENV_VARS.contains(&name)
        || name.starts_with("GIT_CONFIG_KEY_")
        || name.starts_with("GIT_CONFIG_VALUE_")
        || name.contains("__gobby_expansion__")
        || name.contains(['$', '`', '{', '}', '*', '?', '['])
}

/// Fail closed after shell-level selector assignments or declarations.
pub(crate) fn git_selector_setup(raw_parts: &[String], parts: &[String]) -> bool {
    let first = parts.first().map(String::as_str);
    if let Some(command @ ("set" | "setopt" | "unsetopt" | "shopt")) = first {
        let mut words = &parts[1..];
        if command == "set"
            && let Some(end) = words.iter().position(|word| word == "--")
        {
            words = &words[..end];
        }
        return words.iter().any(|word| {
            let folded = word.to_lowercase().replace('_', "");
            let folded = folded.strip_prefix("no").unwrap_or(&folded);
            matches!(folded, "allexport" | "keyword")
                || (command != "shopt"
                    && word.starts_with(['-', '+'])
                    && !matches!(word.as_str(), "-" | "+" | "--")
                    && word.chars().skip(1).any(|char| matches!(char, 'a' | 'k')))
        });
    }
    if first == Some("eval") {
        let Ok(scan) = scan_shell_command(&parts[1..].join(" "), ShellDialect::Bash) else {
            return true;
        };
        return split_shell_segments(&scan.tokens).iter().any(|segment| {
            segment
                .tokens
                .iter()
                .any(|token| git_selector_name(&token.value))
        });
    }
    let words: Vec<&String> = match first {
        None => raw_parts.iter().collect(),
        Some("export" | "declare" | "typeset" | "local" | "readonly" | "integer" | "float") => {
            parts[1..]
                .iter()
                .filter(|word| !word.starts_with(['-', '+']))
                .collect()
        }
        Some(_) => return false,
    };
    words.iter().any(|word| git_selector_name(word))
}

/// Preserve repository selectors lost when transparent wrappers are removed.
///
/// `exported` is Python's `exported_git_selector` context flag: an earlier segment of
/// the same shell exported a selector.
pub(crate) fn git_environment_parts(
    raw_parts: &[String],
    parts: &[String],
    exported: bool,
) -> Vec<String> {
    let Some(first) = parts.first() else {
        return Vec::new();
    };
    if shell_command_name(first) != "git" {
        return parts.to_vec();
    }
    let mut selectors: Vec<String> = Vec::new();
    if exported {
        selectors.push("--git-dir=$GIT_DIR".into());
    }
    let prefix_length = raw_parts
        .len()
        .saturating_sub(strip_shell_wrappers(raw_parts).len());
    for word in &raw_parts[..prefix_length] {
        if !git_selector_name(word) {
            continue;
        }
        let (name, value) = match word.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (word.as_str(), None),
        };
        let name = name.strip_suffix('+').unwrap_or(name);
        match (name, value) {
            ("GIT_ICASE_PATHSPECS", Some(_)) => selectors.push("--icase-pathspecs".into()),
            ("GIT_DIR", Some(value)) => selectors.push(format!("--git-dir={value}")),
            ("GIT_WORK_TREE", Some(value)) => selectors.push(format!("--work-tree={value}")),
            _ => selectors.push("--git-dir=$GIT_DIR".into()),
        }
    }
    std::iter::once(first.clone())
        .chain(selectors)
        .chain(parts[1..].iter().cloned())
        .collect()
}

/// Skip Git global options and resolve only proven directory selectors: the command
/// parts from the subcommand on, the directory Git runs in, and whether a selector
/// left that unknown.
pub(crate) fn git_command_parts(
    parts: &[String],
    cwd: Option<&str>,
    base_cwd: Option<&Path>,
) -> (Vec<String>, Option<String>, bool) {
    let mut index = 1;
    let mut git_cwd = cwd
        .filter(|cwd| !cwd.is_empty())
        .map(str::to_owned)
        .or_else(|| base_cwd.map(|base| base.to_string_lossy().into_owned()));
    let mut unknown = git_cwd
        .as_deref()
        .is_some_and(|cwd| cwd.starts_with(UNRESOLVED_DIRECTORY));
    let mut icase_pathspecs = false;
    while let Some(word) = parts.get(index) {
        match word.as_str() {
            "-C" | "-c" => {
                let Some(value) = parts.get(index + 1) else {
                    unknown = true;
                    break;
                };
                if word == "-C" {
                    if !value.is_empty() {
                        git_cwd = Some(rebase_shell_path(value, git_cwd.as_deref()));
                    }
                    unknown = unknown || contains_unexpanded_shell_reference(value);
                } else if value
                    .split_once('=')
                    .map_or(value.as_str(), |(key, _)| key)
                    .to_lowercase()
                    == "core.worktree"
                {
                    unknown = true;
                }
                index += 2;
            }
            "--icase-pathspecs" => {
                icase_pathspecs = true;
                index += 1;
            }
            "--no-pager"
            | "--paginate"
            | "-p"
            | "--literal-pathspecs"
            | "--glob-pathspecs"
            | "--noglob-pathspecs"
            | "--no-optional-locks"
            | "--no-replace-objects" => index += 1,
            option if option.starts_with('-') => {
                // Resolving GIT_DIR needs Git config/worktree metadata, not a cwd guess.
                unknown = true;
                index += if matches!(
                    option,
                    "--git-dir" | "--work-tree" | "--namespace" | "--exec-path"
                ) {
                    2
                } else {
                    1
                };
            }
            _ => break,
        }
    }
    unknown = unknown
        || (icase_pathspecs
            && parts
                .get(index)
                .is_some_and(|word| matches!(word.as_str(), "checkout" | "restore" | "rm" | "mv")));
    let command = parts
        .first()
        .cloned()
        .into_iter()
        .chain(parts.get(index..).unwrap_or_default().iter().cloned())
        .collect();
    (command, git_cwd, unknown)
}

/// Read flags without interpreting option values or path operands as flags.
fn git_option_flags(
    arguments: &[String],
    value_options: &[&str],
    supported_long_options: &[&str],
) -> (BTreeSet<String>, bool) {
    let mut flags = BTreeSet::new();
    let mut proven_options = true;
    let mut skip_next = false;
    for argument in arguments {
        if skip_next {
            skip_next = false;
            continue;
        }
        if argument == "--" {
            break;
        }
        if argument.starts_with("--") {
            let (option, separator) = match argument.split_once('=') {
                Some((option, _)) => (option, true),
                None => (argument.as_str(), false),
            };
            flags.insert(option.to_owned());
            proven_options = proven_options && supported_long_options.contains(&option);
            skip_next = value_options.contains(&option) && !separator;
        } else if argument.starts_with('-') && argument != "-" {
            let last = argument.chars().count() - 1;
            for (index, character) in argument.chars().enumerate().skip(1) {
                let option = format!("-{character}");
                let takes_value = value_options.contains(&option.as_str());
                flags.insert(option);
                if takes_value {
                    skip_next = index == last;
                    break;
                }
            }
        }
    }
    (flags, proven_options)
}

/// The absolute directory a Git command runs in, honoring a proven `-C`; else None.
pub(crate) fn git_mutation_cwd(
    parts: &[String],
    cwd: Option<&str>,
    base_cwd: Option<&Path>,
) -> Option<String> {
    let (_, git_cwd, unknown) = git_command_parts(parts, cwd, base_cwd);
    git_cwd.filter(|git_cwd| !unknown && !git_cwd.is_empty() && Path::new(git_cwd).is_absolute())
}

/// Prove ordinary Git inspection without resolving executable aliases or config.
pub(crate) fn git_command_is_read_only(parts: &[String]) -> bool {
    if matches!(parts.get(1..).unwrap_or_default(), [only] if matches!(only.as_str(), "--version" | "--help" | "--exec-path"))
    {
        return true;
    }
    let (command, _, _) = git_command_parts(parts, None, None);
    // Only global options configure execution; `git log -c` selects combined diffs.
    let command_index = parts.len() + 1 - command.len();
    let mut index = 1;
    while index < command_index {
        let word = parts[index].as_str();
        if word.starts_with("-c") || word.starts_with("--config-env") || word.starts_with("--exec-path")
        {
            return false;
        }
        index += if matches!(
            word,
            "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path"
        ) {
            2
        } else {
            1
        };
    }
    let operation = command.get(1).map_or("", String::as_str);
    let arguments = command.get(2..).unwrap_or_default();
    if arguments
        .iter()
        .any(|word| word == "--ext-diff" || word.starts_with("--output"))
    {
        return false;
    }
    if operation == "ls-remote" {
        let (flags, _) = git_option_flags(arguments, &["-o", "--server-option", "--sort"], &[]);
        if flags.iter().any(|flag| {
            flag.starts_with("--")
                && ["--upload-pack", "--exec"]
                    .iter()
                    .any(|option| option.starts_with(flag.as_str()))
        }) {
            return false;
        }
    }
    if operation == "grep" {
        let (flags, _) = git_option_flags(
            arguments,
            &[
                "-e",
                "-f",
                "-A",
                "-B",
                "-C",
                "-m",
                "--max-count",
                "--threads",
                "--max-depth",
            ],
            &[],
        );
        if flags.contains("-O")
            || flags.iter().any(|flag| {
                flag.starts_with("--") && "--open-files-in-pager".starts_with(flag.as_str())
            })
        {
            return false;
        }
    }
    match operation {
        "worktree" => {
            arguments.first().map(String::as_str) == Some("list")
                && arguments[1..]
                    .iter()
                    .all(|word| matches!(word.as_str(), "--porcelain" | "-v" | "--verbose"))
        }
        "branch" | "tag" => arguments.iter().all(|word| {
            matches!(
                word.as_str(),
                "--list" | "--show-current" | "--all" | "--remotes" | "-a" | "-r" | "-v" | "-vv"
            )
        }),
        _ => READ_ONLY_OPERATIONS.contains(&operation),
    }
}

/// `_git_add_positional_args_after` (`_normalization_operands.py:616-621`).
pub(crate) fn git_add_positional_args_after(parts: &[String], start: usize) -> Vec<String> {
    let options = set(&["--chmod", "--pathspec-from-file"]);
    shell_positional_args_after(parts, start, "", Some(&options), None)
}

/// `_git_restore_positional_args_after` (`_normalization_operands.py:624-632`).
pub(crate) fn git_restore_positional_args_after(parts: &[String], start: usize) -> Vec<String> {
    let options = set(&["-s", "--source", "--pathspec-from-file"]);
    shell_positional_args_after(parts, start, "", Some(&options), None)
        .into_iter()
        .filter(|candidate| looks_path_target(candidate))
        .collect()
}

/// Whether git grep names a revision before its path separator.
pub(crate) fn git_grep_is_revision_scoped(parts: &[String]) -> bool {
    let before_paths = match parts.iter().position(|part| part == "--") {
        Some(separator) => &parts[..separator],
        None => parts,
    };
    let pattern_from_option = search_has_pattern_option(before_paths, 2, "git");
    let positional = shell_positional_args_after(before_paths, 2, "git", None, None);
    if pattern_from_option {
        !positional.is_empty()
    } else {
        positional.len() > 1
    }
}
