"""Git subcommands for the approval guard: which are built in, and when one runs config.

A subcommand Git does not build in runs whatever a config file defines for it: an alias, or
a ``git-<name>`` program on the exec path. No guard reads config files, so such a subcommand
refuses once any of its words expands. The Rust guard mirrors this module
(``crates/gworkflows/src/normalize/command_match/approval/git_subcommands.rs``).
"""

from __future__ import annotations

from collections.abc import Sequence

# Git subcommands whose operands are revisions or pathspecs. Git runs a program
# from a positional only for subcommands such as `bisect run`, so these stay data.
_GIT_READ_ONLY_SUBCOMMANDS = frozenset(
    {
        "blame",
        "cat-file",
        "describe",
        "diff",
        "log",
        "ls-files",
        "ls-tree",
        "rev-list",
        "rev-parse",
        "show",
        "shortlog",
        "status",
    }
)
_GIT_BUILTIN_SUBCOMMANDS = _GIT_READ_ONLY_SUBCOMMANDS | {
    "add",
    "am",
    "apply",
    "archive",
    "bisect",
    "branch",
    "checkout",
    "cherry-pick",
    "clean",
    "clone",
    "commit",
    "config",
    "fetch",
    "gc",
    "grep",
    "init",
    "merge",
    "mv",
    "notes",
    "pull",
    "push",
    "rebase",
    "reflog",
    "remote",
    "reset",
    "restore",
    "revert",
    "rm",
    "stash",
    "submodule",
    "switch",
    "tag",
    "worktree",
}

# `git --list-cmds=builtins` on Git 2.54.0, less the built-ins that run a command the guard
# cannot see: difftool (the configured diff tool), for-each-repo (git with its arguments),
# hook (a configured hook) and submodule--helper (its foreach command). An alias cannot
# replace a built-in. submodule, mergetool and filter-branch are scripts, so they are absent.
GIT_BUILTINS = frozenset(
    {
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
    }
)

# Git global options that take a value, as the next word or attached after `=`.
_VALUE_OPTIONS = frozenset(
    {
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
    }
)
# Git global options that take no value.
_FLAGS = frozenset(
    {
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
    }
)


def git_runs_configured_command(argv: Sequence[str], expands: Sequence[bool]) -> bool:
    """Whether a Git argv may run a config-defined command with an expanded word.

    ``argv`` starts at ``git``; ``expands[i]`` says whether the source of ``argv[i]``
    expands. A subcommand that is not built in, or is itself expanded, may run whatever a
    config file defines, so it refuses when any word from it on expands. A global option
    the guard does not know may take the next word, so the subcommand is unknown and any
    expanded word from that option on refuses.
    """
    cursor, unknown = 1, None
    while cursor < len(argv):
        word = argv[cursor]
        if word in _VALUE_OPTIONS:
            cursor += 2
        elif word in _FLAGS or ("=" in word and word.partition("=")[0] in _VALUE_OPTIONS):
            cursor += 1
        elif word.startswith("-"):
            unknown = cursor if unknown is None else unknown
            cursor += 1
        else:
            break
    builtin = cursor < len(argv) and argv[cursor] in GIT_BUILTINS and not expands[cursor]
    if builtin and unknown is None:
        return False
    return any(expands[cursor if unknown is None else unknown :])
