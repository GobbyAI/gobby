use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::{GitArgs, GitArgsError, PathKind, PathOperand, clean_git_environment};

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[test]
fn accepts_checkout_read_subcommands_and_globals() {
    for command in [
        &["rev-parse", "--show-toplevel"][..],
        &["rev-parse", "--absolute-git-dir"],
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        &["rev-parse", "-q", "--verify", "MERGE_HEAD"],
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            "@{-1}^{commit}",
        ],
        &[
            "rev-parse",
            "--git-path",
            "rebase-merge",
            "--git-path",
            "rebase-apply",
        ],
        &["diff", "HEAD", "--name-status"],
        &["diff", "HEAD", "--stat"],
        &[
            "diff",
            "--cached",
            "--name-only",
            "-z",
            "--diff-filter=ACDMRTUXB",
        ],
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            "HEAD...MERGE_HEAD",
        ],
        &["diff", "-z", "--name-only", "--diff-filter=U"],
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "--no-relative",
            "--ignore-submodules=none",
            "-z",
            "--",
            ":(top)dir/**",
        ],
        &[
            "ls-files",
            "-z",
            "--full-name",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            "file",
        ],
        &["ls-tree", "-r", "--name-only", "-z", "MERGE_HEAD"],
        &["ls-tree", "--name-only", "HEAD", "--", "file"],
        &["status", "--porcelain", "--untracked-files=no"],
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--",
            "file",
        ],
        &["log", "-1", "--format=%ct", "--", "file"],
        &["log", "-20", "--format=%H|%s"],
        &["check-ignore", "--stdin", "-z"],
        &["merge-base", "--is-ancestor", "HEAD", "refs/heads/topic"],
        &["merge-base", "HEAD", "MERGE_HEAD"],
        &[
            "rev-list",
            "HEAD",
            "^refs/heads/base",
            "^refs/heads/main",
            "--",
        ],
        &[
            "diff-tree",
            "--root",
            "--no-commit-id",
            "--name-only",
            "-r",
            "--no-renames",
            "-z",
            "--diff-merges=first-parent",
            "CHERRY_PICK_HEAD",
        ],
    ] {
        let mut input = args(&[
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "--literal-pathspecs",
            "--no-optional-locks",
        ]);
        input.extend(args(command));
        assert!(GitArgs::parse(&input).is_ok(), "{}", command[0]);
    }
}

#[test]
fn rejects_unapproved_subcommand_options_and_ambiguous_operands() {
    for command in [
        &["diff", "--name-st"][..],
        &["diff", "--output-indicator-new=+"],
        &["diff", "--stat=arbitrary"],
        &["diff", "file1", "file2"],
        &["ls-files", "--cached=true"],
        &["status", "--untracked-files=normal", "--porcelain"],
        &["status", "--porcelain=v1", "unseparated-file"],
        &["log", "-1", "--format=%B"],
        &["check-ignore", "--std", "-z"],
        &["merge-base", "--is-ancestor", "HEAD"],
        &["rev-list", "HEAD", "--", "file"],
        &["rev-parse", "--git-path", "other-name"],
        &["diff-tree", "--name-only", "CHERRY_PICK_HEAD"],
    ] {
        assert!(matches!(
            GitArgs::parse(&args(command)),
            Err(GitArgsError::InvalidPayload)
        ));
    }
}

#[test]
fn rejects_malformed_globals_and_disallowed_subcommands() {
    for input in [
        &[][..],
        &["push"],
        &["help", "diff"],
        &["-c", "core.fsmonitor=true", "status"],
        &["-c"],
        &["--no-pager"],
        &["-C"],
        &["--git-dir"],
        &["--work-tree"],
        &["--paginate", "status"],
        &["--", "status"],
        &["status", "bad\0path"],
    ] {
        assert!(matches!(
            GitArgs::parse(&args(input)),
            Err(GitArgsError::InvalidPayload)
        ));
    }
}

#[test]
fn rejects_blocked_arguments_even_after_a_separator_or_as_a_global_operand() {
    for blocked in [
        "--output",
        "--output=result",
        "--no-index",
        "--ext-diff",
        "--textconv",
        "-O",
        "-Oorder",
        "--orderfile",
        "--orderfile=order",
        "--exclude-from=rules",
        "--exclude-from",
        "--open-files-in-pager",
        "--open-files-in-pager=program",
    ] {
        assert!(matches!(
            GitArgs::parse(&args(&["diff", "--", blocked])),
            Err(GitArgsError::InvalidPayload)
        ));
        assert!(matches!(
            GitArgs::parse(&args(&["-C", blocked, "ls-files"])),
            Err(GitArgsError::InvalidPayload)
        ));
    }
}

#[test]
fn returns_typed_global_path_operands_only() {
    let input = args(&[
        "--git-dir=.git",
        "-C",
        "parent",
        "--work-tree",
        "tree",
        "-C",
        "child",
        "ls-files",
        "--",
        "tracked.txt",
    ]);
    let parsed = GitArgs::parse(&input).unwrap();
    let operands: Vec<_> = parsed
        .path_operands()
        .map(|operand| (operand.kind, operand.path))
        .collect();
    assert_eq!(
        operands,
        [
            (PathKind::GitDirectory, Path::new(".git")),
            (PathKind::ChangeDirectory, Path::new("parent")),
            (PathKind::WorkTree, Path::new("tree")),
            (PathKind::ChangeDirectory, Path::new("child")),
        ]
    );
}

#[test]
fn command_uses_admitted_paths_and_git_working_directory_semantics() {
    let input = args(&[
        "--git-dir",
        "metadata",
        "-C",
        "a",
        "--work-tree=tree",
        "-C",
        "b",
        "--literal-pathspecs",
        "log",
        "-1",
        "--format=%ct",
        "--",
        "notes",
    ]);
    let parsed = GitArgs::parse(&input).unwrap();
    let mut seen = Vec::new();
    let command = parsed
        .command(
            Path::new("/node/bin/git"),
            Path::new("/checkout"),
            |operand: PathOperand<'_>, cwd| {
                seen.push((operand.kind, cwd.to_owned()));
                Some(cwd.join(operand.path))
            },
        )
        .unwrap();

    assert_eq!(
        seen,
        [
            (PathKind::ChangeDirectory, PathBuf::from("/checkout")),
            (PathKind::ChangeDirectory, PathBuf::from("/checkout/a")),
            (PathKind::GitDirectory, PathBuf::from("/checkout/a/b")),
            (PathKind::WorkTree, PathBuf::from("/checkout/a/b")),
            (
                PathKind::Pathspec { literal: true },
                PathBuf::from("/checkout/a/b")
            ),
        ]
    );
    assert!(command.get_program() == OsStr::new("/node/bin/git"));
    assert_eq!(command.get_current_dir(), Some(Path::new("/checkout/a/b")));
    assert!(
        command.get_args().eq([
            "--no-pager",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "--git-dir",
            "/checkout/a/b/metadata",
            "--work-tree",
            "/checkout/a/b/tree",
            "--literal-pathspecs",
            "log",
            "--no-ext-diff",
            "--no-textconv",
            "-1",
            "--format=%ct",
            "--",
            "/checkout/a/b/notes",
        ]
        .map(OsStr::new))
    );
    assert!(
        command
            .get_envs()
            .filter(|(key, _)| key.as_encoded_bytes().starts_with(b"GIT_"))
            .eq([(OsStr::new("GIT_OPTIONAL_LOCKS"), Some(OsStr::new("0")))])
    );
}

#[test]
fn command_refuses_unadmitted_and_relative_admission_results() {
    for globals in [
        ["-C", "blocked"],
        ["--git-dir", "blocked"],
        ["--work-tree", "blocked"],
    ] {
        let input = args(&[globals[0], globals[1], "status", "--porcelain"]);
        let parsed = GitArgs::parse(&input).unwrap();
        for admitted in [None, Some(PathBuf::from("still-relative"))] {
            assert!(matches!(
                parsed.command(
                    Path::new("/node/bin/git"),
                    Path::new("/checkout"),
                    |_, _| { admitted.clone() }
                ),
                Err(GitArgsError::Outside)
            ));
        }
    }
}

#[test]
fn command_requires_admission_of_every_pathspec_after_the_boundary() {
    let input = args(&["diff", "--name-only", "--", ":(top)dir/**", "--file"]);
    let parsed = GitArgs::parse(&input).unwrap();
    let mut seen = Vec::new();
    let result = parsed.command(
        Path::new("/node/bin/git"),
        Path::new("/checkout"),
        |operand, cwd| {
            assert_eq!(operand.kind, PathKind::Pathspec { literal: false });
            assert_eq!(cwd, Path::new("/checkout"));
            seen.push(operand.path.to_owned());
            (operand.path != Path::new("--file")).then(|| operand.path.to_owned())
        },
    );
    assert!(matches!(result, Err(GitArgsError::Outside)));
    assert_eq!(
        seen,
        [PathBuf::from(":(top)dir/**"), PathBuf::from("--file")]
    );
}

#[test]
fn diff_revision_operands_have_an_explicit_pathspec_boundary() {
    for revision in [
        "HEAD",
        "HEAD...MERGE_HEAD",
        "0123456789abcdef0123456789abcdef01234567",
    ] {
        let input = args(&["diff", revision, "--name-only"]);
        let parsed = GitArgs::parse(&input).unwrap();
        let command = parsed
            .command(
                Path::new("/node/bin/git"),
                Path::new("/checkout"),
                |_, _| panic!("revision-only diff must not admit a pathspec"),
            )
            .unwrap();
        let arguments: Vec<_> = command.get_args().collect();
        assert!(arguments.ends_with(&[
            OsStr::new(revision),
            OsStr::new("--name-only"),
            OsStr::new("--"),
        ]));
    }
}

#[test]
fn clean_environment_replaces_the_entire_git_namespace_and_keeps_other_keys() {
    let inherited = [
        ("GIT_DIR", "redirected"),
        ("GIT_WORK_TREE", "redirected"),
        ("GIT_CONFIG_COUNT", "2"),
        ("GIT_OPTIONAL_LOCKS", "1"),
        ("GIT_FUTURE_KEY", "anything"),
        ("HOME", "/fixture"),
        ("GITHUB_ACTIONS", "true"),
    ]
    .map(|(key, value)| (OsString::from(key), OsString::from(value)));
    let env = clean_git_environment(inherited).collect::<Vec<_>>();
    assert!(
        env.iter()
            .map(|(key, value)| (key.as_os_str(), value.as_os_str()))
            .eq([
                ("HOME", "/fixture"),
                ("GITHUB_ACTIONS", "true"),
                ("GIT_OPTIONAL_LOCKS", "0"),
            ]
            .map(|(key, value)| (OsStr::new(key), OsStr::new(value))))
    );
}
