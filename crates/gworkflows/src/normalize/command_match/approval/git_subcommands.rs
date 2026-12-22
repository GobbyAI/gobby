//! Git subcommands: which are built in, and when one may run a config-defined command
//! (`src/gobby/workflows/approval_git_subcommands.py`).
//!
//! A subcommand Git does not build in runs whatever a config file defines for it: an alias,
//! or a `git-<name>` program on the exec path. No guard reads config files, so such a
//! subcommand refuses once any of its words expands.

use super::Guarded;
use super::words::{WordSyntax, has_active, word_syntax};

/// `git --list-cmds=builtins` on Git 2.54.0, less the built-ins that run a command the guard
/// cannot see: difftool (the configured diff tool), for-each-repo (git with its arguments),
/// hook (a configured hook) and submodule--helper (its foreach command). An alias cannot
/// replace a built-in. submodule, mergetool and filter-branch are scripts, so they are absent.
const GIT_BUILTINS: &[&str] = &[
    "add",
    "am",
    "annotate",
    "apply",
    "archive",
    "backfill",
    "bisect",
    "blame",
    "branch",
    "bugreport",
    "bundle",
    "cat-file",
    "check-attr",
    "check-ignore",
    "check-mailmap",
    "check-ref-format",
    "checkout",
    "checkout--worker",
    "checkout-index",
    "cherry",
    "cherry-pick",
    "clean",
    "clone",
    "column",
    "commit",
    "commit-graph",
    "commit-tree",
    "config",
    "count-objects",
    "credential",
    "credential-cache",
    "credential-cache--daemon",
    "credential-store",
    "describe",
    "diagnose",
    "diff",
    "diff-files",
    "diff-index",
    "diff-pairs",
    "diff-tree",
    "fast-export",
    "fast-import",
    "fetch",
    "fetch-pack",
    "fmt-merge-msg",
    "for-each-ref",
    "format-patch",
    "fsck",
    "fsck-objects",
    "fsmonitor--daemon",
    "gc",
    "get-tar-commit-id",
    "grep",
    "hash-object",
    "help",
    "history",
    "index-pack",
    "init",
    "init-db",
    "interpret-trailers",
    "last-modified",
    "log",
    "ls-files",
    "ls-remote",
    "ls-tree",
    "mailinfo",
    "mailsplit",
    "maintenance",
    "merge",
    "merge-base",
    "merge-file",
    "merge-index",
    "merge-ours",
    "merge-recursive",
    "merge-recursive-ours",
    "merge-recursive-theirs",
    "merge-subtree",
    "merge-tree",
    "mktag",
    "mktree",
    "multi-pack-index",
    "mv",
    "name-rev",
    "notes",
    "pack-objects",
    "pack-redundant",
    "pack-refs",
    "patch-id",
    "pickaxe",
    "prune",
    "prune-packed",
    "pull",
    "push",
    "range-diff",
    "read-tree",
    "rebase",
    "receive-pack",
    "reflog",
    "refs",
    "remote",
    "remote-ext",
    "remote-fd",
    "repack",
    "replace",
    "replay",
    "repo",
    "rerere",
    "reset",
    "restore",
    "rev-list",
    "rev-parse",
    "revert",
    "rm",
    "send-pack",
    "shortlog",
    "show",
    "show-branch",
    "show-index",
    "show-ref",
    "sparse-checkout",
    "stage",
    "stash",
    "status",
    "stripspace",
    "switch",
    "symbolic-ref",
    "tag",
    "unpack-file",
    "unpack-objects",
    "update-index",
    "update-ref",
    "update-server-info",
    "upload-archive",
    "upload-archive--writer",
    "upload-pack",
    "var",
    "verify-commit",
    "verify-pack",
    "verify-tag",
    "version",
    "whatchanged",
    "worktree",
    "write-tree",
];

/// Git global options that take a value, as the next word or attached after `=`.
const VALUE_OPTIONS: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--exec-path",
    "--config-env",
    "--super-prefix",
    "--attr-source",
    "--list-cmds",
];

/// Git global options that take no value.
const FLAGS: &[&str] = &[
    "-p",
    "--paginate",
    "-P",
    "--no-pager",
    "--bare",
    "--no-replace-objects",
    "--no-lazy-fetch",
    "--no-optional-locks",
    "--no-advice",
    "--literal-pathspecs",
    "--glob-pathspecs",
    "--noglob-pathspecs",
    "--icase-pathspecs",
    "--html-path",
    "--man-path",
    "--info-path",
    "-v",
    "--version",
    "-h",
    "--help",
];

/// Whether a word expands: a parameter, substitution, brace, glob or process substitution
/// (`_git_word_expands`). `$'...'` is quoting, so it does not expand. A word that opens with
/// an unquoted parenthesis is the body of `<(...)` or `>(...)`.
pub(super) fn word_expands(raw: &str) -> Guarded<bool> {
    if word_syntax(raw)? != WordSyntax::Literal || raw.starts_with('(') {
        return Ok(true);
    }
    has_active(raw, "*?[")
}

/// Whether a Git argv may run a config-defined command with an expanded word
/// (`git_runs_configured_command`).
///
/// `argv` starts at `git`; `expands[i]` says whether the source of `argv[i]` expands. A
/// subcommand that is not built in, or is itself expanded, may run whatever a config file
/// defines, so it refuses when any word from it on expands. A global option the guard does
/// not know may take the next word, so the subcommand is unknown and any expanded word from
/// that option on refuses.
pub(super) fn runs_configured_command(argv: &[String], expands: &[bool]) -> bool {
    let mut cursor = 1;
    let mut unknown = None;
    while let Some(word) = argv.get(cursor) {
        let word = word.as_str();
        let attached = word
            .split_once('=')
            .is_some_and(|(option, _)| VALUE_OPTIONS.contains(&option));
        if VALUE_OPTIONS.contains(&word) {
            cursor += 2;
        } else if FLAGS.contains(&word) || attached {
            cursor += 1;
        } else if word.starts_with('-') {
            unknown.get_or_insert(cursor);
            cursor += 1;
        } else {
            break;
        }
    }
    let builtin = argv
        .get(cursor)
        .is_some_and(|word| GIT_BUILTINS.contains(&word.as_str()) && !expands[cursor]);
    if builtin && unknown.is_none() {
        return false;
    }
    expands
        .get(unknown.unwrap_or(cursor)..)
        .is_some_and(|rest| rest.iter().any(|&expands| expands))
}
