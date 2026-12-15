//! What Git runs from its arguments, configuration and environment
//! (`approval_git_scripts.py`, and `_git_alias_stage` in `approval_brace_guard.py`).

use super::unwrapped;
use crate::normalize::launch::basename;
use crate::normalize::words::{EnvironmentChange, UnwrapOptions, assignment, shlex_join, unwrap};

/// Git global options that take the next word.
pub(crate) const GIT_VALUE_OPTIONS: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--exec-path",
];
/// Git global options that take no value.
pub(crate) const GIT_FLAGS: &[&str] = &[
    "--no-pager",
    "--paginate",
    "-p",
    "--bare",
    "--literal-pathspecs",
    "--no-optional-locks",
];

/// Configuration keys whose value Git runs.
const CONFIG_KEYS: &[&str] = &[
    "core.sshcommand",
    "core.pager",
    "core.editor",
    "core.fsmonitor",
    "core.askpass",
    "core.gitproxy",
    "sequence.editor",
    "diff.external",
    "credential.helper",
    "gpg.program",
];
/// Sections and final keys, around a subsection name, whose value Git runs. The last field is
/// the marker that Git's convention for that key puts before a shell command.
const CONFIG_SUBSECTIONS: &[(&str, &str, &str)] = &[
    ("credential", "helper", "!"),
    ("diff", "command", ""),
    ("diff", "textconv", ""),
    ("difftool", "cmd", ""),
    ("mergetool", "cmd", ""),
    ("merge", "driver", ""),
    ("filter", "clean", ""),
    ("filter", "smudge", ""),
    ("filter", "process", ""),
    ("remote", "uploadpack", ""),
    ("remote", "receivepack", ""),
];
/// Key prefixes whose value Git runs when it starts with the marker.
const CONFIG_PREFIXES: &[(&str, &str)] = &[("pager.", ""), ("alias.", "!")];
const COMMAND_VARIABLES: &[&str] = &[
    "GIT_SSH_COMMAND",
    "GIT_PAGER",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "GIT_EXTERNAL_DIFF",
    "GIT_ASKPASS",
    "GIT_PROXY_COMMAND",
];

/// The options of `subcommand` whose value Git runs.
fn script_options(subcommand: &str) -> &'static [&'static str] {
    match subcommand {
        "filter-branch" => &[
            "--setup",
            "--env-filter",
            "--tree-filter",
            "--index-filter",
            "--parent-filter",
            "--msg-filter",
            "--commit-filter",
            "--tag-name-filter",
        ],
        "rebase" => &["-x", "--exec"],
        "clone" => &["-u", "--upload-pack"],
        "fetch" | "pull" | "ls-remote" => &["--upload-pack"],
        "push" => &["--receive-pack", "--exec"],
        "archive" => &["--exec"],
        "difftool" => &["-x", "--extcmd"],
        "grep" => &["-O", "--open-files-in-pager"],
        _ => &[],
    }
}

/// The words a Git global option takes, itself included, or `None` for another word.
pub(super) fn global_option_words(word: &str) -> Option<usize> {
    if GIT_VALUE_OPTIONS.contains(&word) {
        return Some(2);
    }
    let attached = word
        .split_once('=')
        .is_some_and(|(option, _)| GIT_VALUE_OPTIONS.contains(&option));
    (attached || GIT_FLAGS.contains(&word)).then_some(1)
}

/// `words` without the leading flags `git submodule` and its `foreach` accept.
pub(super) fn after_flags<'a>(mut words: &'a [String], flags: &[&str]) -> &'a [String] {
    while words
        .first()
        .is_some_and(|word| flags.contains(&word.as_str()))
    {
        words = &words[1..];
    }
    words
}

/// The assignments in effect for a Git stage, through any execution wrapper; `None` when the
/// stage does not run Git. Python reads only the assignments that lead the stage, so a
/// wrapper such as `env` hides the rest from it.
fn git_environment(words: &[String]) -> Option<Vec<(String, String)>> {
    let stage = unwrap(words, UnwrapOptions::default());
    if basename(stage.words.first()?) != "git" {
        return None;
    }
    Some(
        stage
            .environment
            .into_iter()
            .filter_map(|change| match change {
                EnvironmentChange::Assign(key, value) => Some((key, value)),
                EnvironmentChange::Clear | EnvironmentChange::Unset(_) => None,
            })
            .collect(),
    )
}

/// The index of a `GIT_CONFIG_KEY_n` or `GIT_CONFIG_VALUE_n` variable.
fn config_index<'a>(variable: &'a str, stem: &str) -> Option<&'a str> {
    variable
        .strip_prefix(stem)
        .filter(|index| !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Whether a variable sets Git configuration, which can define an alias.
fn configures(variable: &str) -> bool {
    matches!(variable, "GIT_CONFIG_PARAMETERS" | "GIT_CONFIG_COUNT")
        || config_index(variable, "GIT_CONFIG_KEY_").is_some()
        || config_index(variable, "GIT_CONFIG_VALUE_").is_some()
}

pub(super) fn runs_git(words: &[String]) -> bool {
    git_environment(words).is_some()
}

/// The Git settings in a stage's words. A setting can outlast its stage (`export`, `declare`,
/// `set -a`) or reach Git through a child process, so any word that assigns one counts,
/// whatever command it belongs to.
pub(super) fn settings(words: &[String]) -> impl Iterator<Item = (String, String)> + '_ {
    words
        .iter()
        .filter_map(|word| assignment(word))
        .filter(|(name, _)| COMMAND_VARIABLES.contains(name) || configures(name))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
}

/// Whether any of `settings` sets Git configuration.
pub(super) fn sets_configuration(settings: &[(String, String)]) -> bool {
    settings.iter().any(|(name, _)| configures(name))
}

/// Whether a stage sets Git configuration or runs Git.
pub(super) fn configured_stage(words: &[String]) -> bool {
    // A subshell's parenthesis scans as part of its first word.
    let words: Vec<String> = words
        .iter()
        .map(|word| word.trim_start_matches('(').to_owned())
        .skip_while(String::is_empty)
        .collect();
    runs_git(&words) || settings(&words).any(|(name, _)| configures(&name))
}

/// Whether a stage configures a Git alias in its own text (`_git_alias_stage`).
pub(super) fn alias_stage(words: &[String]) -> bool {
    let Some(environment) = git_environment(words) else {
        return false;
    };
    if sets_configuration(&environment) {
        return true;
    }
    let names_alias = |text: &str| text.to_lowercase().starts_with("alias.");
    words.iter().enumerate().any(|(index, word)| {
        let lowered = word.to_lowercase();
        ((word == "-c" || lowered == "--config-env")
            && words.get(index + 1).is_some_and(|next| names_alias(next)))
            || word.strip_prefix("-c").is_some_and(names_alias)
            || lowered.starts_with("--config-env=alias.")
    })
}

/// The command a configuration assignment makes Git run.
fn config_script(key: &str, value: &str) -> Option<String> {
    let key = key.to_lowercase();
    let segments: Vec<&str> = key.split('.').collect();
    let marker = CONFIG_SUBSECTIONS
        .iter()
        .find(|(section, name, _)| {
            segments.first() == Some(section) && segments.last() == Some(name)
        })
        .map(|(_, _, marker)| *marker);
    if CONFIG_KEYS.contains(&key.as_str()) || (segments.len() >= 3 && marker.is_some()) {
        let script = marker.and_then(|marker| value.strip_prefix(marker));
        return Some(script.unwrap_or(value).to_owned());
    }
    CONFIG_PREFIXES.iter().find_map(|(prefix, marker)| {
        let named = key
            .strip_prefix(prefix)
            .is_some_and(|rest| !rest.is_empty());
        value
            .strip_prefix(marker)
            .filter(|_| named)
            .map(str::to_owned)
    })
}

/// The commands Git runs from its environment. The order in which assignments take effect is
/// not known, so a key is read with every value its index was given.
pub(super) fn environment_scripts(environment: &[(String, String)]) -> Vec<String> {
    let mut scripts = Vec::new();
    for (name, text) in environment {
        if COMMAND_VARIABLES.contains(&name.as_str()) {
            scripts.push(text.clone());
        } else if let Some(index) = config_index(name, "GIT_CONFIG_KEY_") {
            let values = environment
                .iter()
                .filter(|(name, _)| config_index(name, "GIT_CONFIG_VALUE_") == Some(index));
            scripts.extend(values.filter_map(|(_, value)| config_script(text, value)));
        }
    }
    scripts
}

/// Collect the scripts of Git's `-c` options and return the subcommand's words.
fn after_global_options<'a>(argv: &'a [String], scripts: &mut Vec<String>) -> &'a [String] {
    let mut rest = &argv[1..];
    while let Some(word) = rest.first() {
        let assignment = match word.strip_prefix("-c") {
            Some("") => rest.get(1).map(String::as_str),
            attached => attached,
        };
        if let Some((key, value)) = assignment.and_then(|assignment| assignment.split_once('=')) {
            scripts.extend(config_script(key, value));
        }
        let count = match global_option_words(word) {
            Some(count) => count,
            None if word.starts_with("-c") => 1,
            None if word == "--" => return &rest[1..],
            None => break,
        };
        rest = rest.get(count..).unwrap_or_default();
    }
    rest
}

/// The scripts a Git subcommand runs from its own arguments.
fn subcommand_scripts(subcommand: &str, args: &[String], scripts: &mut Vec<String>) {
    match subcommand {
        "submodule" => {
            let action = after_flags(args, &["--quiet", "-q"]);
            if action.first().is_some_and(|word| word == "foreach") {
                let target = after_flags(&action[1..], &["--recursive", "--quiet", "-q"]);
                scripts.push(target.join(" "));
            }
        }
        // `bisect run` executes its argv, so each word stays one word.
        "bisect" if args.first().is_some_and(|word| word == "run") => {
            scripts.push(shlex_join(&args[1..]));
        }
        _ => {}
    }
    let options = script_options(subcommand);
    for (index, word) in args.iter().enumerate() {
        if word == "--" {
            break;
        }
        if let Some(attached) = script_option(word, options) {
            let value = attached.or_else(|| args.get(index + 1).map(String::as_str));
            scripts.extend(value.map(str::to_owned));
        }
    }
}

/// Whether `word` is one of `options`, with the value attached to it, if any. An ambiguous
/// long prefix counts as an option.
fn script_option<'a>(word: &'a str, options: &[&str]) -> Option<Option<&'a str>> {
    if word.starts_with("--") {
        let (name, attached) = word
            .split_once('=')
            .map_or((word, None), |(name, value)| (name, Some(value)));
        let named = name.len() > 2 && options.iter().any(|option| option.starts_with(name));
        return named.then_some(attached);
    }
    let cluster = word.strip_prefix('-')?;
    for (index, letter) in cluster.char_indices() {
        if !letter.is_ascii_alphabetic() {
            return None;
        }
        if options.contains(&format!("-{letter}").as_str()) {
            let attached = &cluster[index + 1..];
            return Some(
                (!attached.is_empty()).then(|| attached.strip_prefix('=').unwrap_or(attached)),
            );
        }
    }
    None
}

/// The text Git runs in each stage, never ordinary option or operand data
/// (`git_shell_scripts`).
pub(super) fn shell_scripts(stages: &[Vec<String>]) -> Vec<String> {
    let mut scripts = Vec::new();
    for stage in stages {
        let Some(environment) = git_environment(stage) else {
            continue;
        };
        scripts.extend(environment_scripts(&environment));
        let argv = unwrapped(stage);
        if let [subcommand, args @ ..] = after_global_options(&argv, &mut scripts) {
            subcommand_scripts(subcommand, args, &mut scripts);
        }
    }
    scripts
}
