use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::{GitArgs, GitArgsError, PathKind, PathOperand, clean_git_environment};

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[test]
fn accepts_checkout_read_subcommands_and_globals() {
    for subcommand in [
        "rev-parse",
        "diff",
        "ls-files",
        "ls-tree",
        "status",
        "log",
        "check-ignore",
        "merge-base",
        "rev-list",
    ] {
        let input = args(&[
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "--literal-pathspecs",
            "--no-optional-locks",
            subcommand,
        ]);
        assert!(GitArgs::parse(&input).is_ok(), "{subcommand}");
    }
    assert!(GitArgs::parse(&args(&["diff", "--output-indicator-new=+", "--", "file"])).is_ok());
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
        ]
    );
    assert!(command.get_program() == OsStr::new("/node/bin/git"));
    assert_eq!(command.get_current_dir(), Some(Path::new("/checkout/a/b")));
    assert!(
        command.get_args().eq([
            "--git-dir",
            "/checkout/a/b/metadata",
            "--work-tree",
            "/checkout/a/b/tree",
            "--literal-pathspecs",
            "log",
            "--",
            "notes",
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
        let input = args(&[globals[0], globals[1], "status"]);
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
