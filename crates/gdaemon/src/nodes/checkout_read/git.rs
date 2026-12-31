//! Argument validation and command preparation for the node's `checkout.read`.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(test)]
#[path = "git/tests.rs"]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GitArgsError {
    InvalidPayload,
    Outside,
}

impl fmt::Display for GitArgsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidPayload => "Git arguments are not admitted by checkout.read",
            Self::Outside => "A Git path operand was not admitted for this checkout",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PathKind {
    ChangeDirectory,
    GitDirectory,
    WorkTree,
    Pathspec { literal: bool },
}

#[derive(Clone, Copy)]
pub(super) struct PathOperand<'args> {
    pub(super) kind: PathKind,
    pub(super) path: &'args Path,
}

enum ReadArg<'args> {
    Option(&'static str),
    Revision(&'args str),
    Count(&'args str),
}

struct ReadCommand<'args> {
    name: &'args str,
    arguments: Vec<ReadArg<'args>>,
    pathspecs: Option<&'args [String]>,
}

pub(super) struct GitArgs<'args> {
    globals: Vec<PathOperand<'args>>,
    literal_pathspecs: bool,
    read: ReadCommand<'args>,
}

impl<'args> GitArgs<'args> {
    pub(super) fn parse(args: &'args [String]) -> Result<Self, GitArgsError> {
        if args.iter().any(|arg| arg.contains('\0') || forbidden(arg)) {
            return Err(GitArgsError::InvalidPayload);
        }

        let mut globals = Vec::new();
        let mut literal_pathspecs = false;
        let mut remaining = args;
        while let Some((arg, tail)) = remaining.split_first() {
            remaining = tail;
            match arg.as_str() {
                "rev-parse" | "diff" | "ls-files" | "ls-tree" | "status" | "log"
                | "check-ignore" | "merge-base" | "rev-list" | "diff-tree" => {
                    return Ok(Self {
                        globals,
                        literal_pathspecs,
                        read: parse_read_command(arg, tail)?,
                    });
                }
                "--literal-pathspecs" => literal_pathspecs = true,
                "--no-optional-locks" | "--no-pager" => {}
                "-c" => {
                    let (value, tail) = tail.split_first().ok_or(GitArgsError::InvalidPayload)?;
                    if value != "core.fsmonitor=false" {
                        return Err(GitArgsError::InvalidPayload);
                    }
                    remaining = tail;
                }
                _ => globals.push(parse_path_operand(arg, &mut remaining)?),
            }
        }
        Err(GitArgsError::InvalidPayload)
    }

    /// Returns the global path operands in wire order. Parsing does not admit a path.
    pub(super) fn path_operands(&self) -> impl Iterator<Item = PathOperand<'args>> + '_ {
        self.globals.iter().copied()
    }

    /// Prepare a command for a node-selected executable and a proven initial directory.
    /// The caller retains checkout, repository metadata, configuration and operand proofs
    /// through execution. The callback declines unproven operands. It supplies absolute
    /// paths for globals and literal pathspecs and preserves admitted Git expressions.
    pub(super) fn command(
        &self,
        git_executable: &Path,
        proven_cwd: &Path,
        mut admit: impl FnMut(PathOperand<'args>, &Path) -> Option<PathBuf>,
    ) -> Result<Command, GitArgsError> {
        if !git_executable.is_absolute() || !proven_cwd.is_absolute() {
            return Err(GitArgsError::InvalidPayload);
        }

        // Git applies each -C from the preceding working directory. Relative metadata
        // and work-tree paths are interpreted against the final working directory.
        let mut cwd = proven_cwd.to_owned();
        for operand in self
            .path_operands()
            .filter(|operand| operand.kind == PathKind::ChangeDirectory)
        {
            cwd = admit_absolute(&mut admit, operand, &cwd)?;
        }

        let mut command = Command::new(git_executable);
        command.args([
            "--no-pager",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ]);
        for operand in self.path_operands() {
            let option = match operand.kind {
                PathKind::ChangeDirectory => continue,
                PathKind::GitDirectory => "--git-dir",
                PathKind::WorkTree => "--work-tree",
                PathKind::Pathspec { .. } => return Err(GitArgsError::InvalidPayload),
            };
            command
                .arg(option)
                .arg(admit_absolute(&mut admit, operand, &cwd)?);
        }
        if self.literal_pathspecs {
            command.arg("--literal-pathspecs");
        }
        command.arg(self.read.name);
        if matches!(self.read.name, "diff" | "diff-tree" | "log") {
            command.args(["--no-ext-diff", "--no-textconv"]);
        }
        for argument in &self.read.arguments {
            let value = match argument {
                ReadArg::Option(value) | ReadArg::Revision(value) | ReadArg::Count(value) => value,
            };
            command.arg(value);
        }
        if let Some(pathspecs) = self.read.pathspecs {
            command.arg("--");
            for value in pathspecs {
                let operand = PathOperand {
                    kind: PathKind::Pathspec {
                        literal: self.literal_pathspecs,
                    },
                    path: Path::new(value),
                };
                let admitted = if self.literal_pathspecs {
                    admit_absolute(&mut admit, operand, &cwd)?
                } else {
                    admit(operand, &cwd)
                        .filter(|path| path.as_os_str() == operand.path.as_os_str())
                        .ok_or(GitArgsError::Outside)?
                };
                command.arg(admitted);
            }
        }
        command
            .current_dir(cwd)
            .env_clear()
            .envs(clean_git_environment(std::env::vars_os()));
        Ok(command)
    }
}

fn parse_read_command<'args>(
    name: &'args str,
    tail: &'args [String],
) -> Result<ReadCommand<'args>, GitArgsError> {
    let (before_paths, pathspecs) = match tail.iter().position(|arg| arg == "--") {
        Some(index) => (&tail[..index], Some(&tail[index + 1..])),
        // Keep diff's revision operands ahead of an explicit pathspec boundary.
        None if name == "diff" => (tail, Some(&[] as &[String])),
        None => (tail, None),
    };
    if pathspecs.is_some_and(|paths| !paths.is_empty())
        && !matches!(name, "diff" | "ls-files" | "ls-tree" | "status" | "log")
    {
        return Err(GitArgsError::InvalidPayload);
    }
    if pathspecs.is_some()
        && matches!(
            name,
            "rev-parse" | "check-ignore" | "merge-base" | "diff-tree"
        )
    {
        return Err(GitArgsError::InvalidPayload);
    }
    let before: Vec<_> = before_paths.iter().map(String::as_str).collect();
    let arguments = match name {
        "rev-parse" => parse_rev_parse(&before)?,
        "diff" => mixed_arguments(
            &before,
            &[
                "--cached",
                "--name-only",
                "--name-status",
                "--stat",
                "-z",
                "--no-renames",
                "--no-relative",
                "--ignore-submodules=none",
                "--diff-filter=U",
                "--diff-filter=ACDMRTUXB",
            ],
            |value| matches!(value, "HEAD" | "HEAD...MERGE_HEAD") || object_id(value),
            |count| count <= 2,
        )?,
        "ls-files" => mixed_arguments(
            &before,
            &[
                "--cached",
                "--others",
                "--exclude-standard",
                "--full-name",
                "-z",
            ],
            |_| false,
            |count| count == 0,
        )?,
        "ls-tree" => mixed_arguments(
            &before,
            &["--name-only", "-r", "-z"],
            |value| matches!(value, "HEAD" | "MERGE_HEAD") || object_id(value),
            |count| count == 1,
        )?,
        "status" if before.contains(&"--porcelain") || before.contains(&"--porcelain=v1") => {
            mixed_arguments(
                &before,
                &[
                    "--porcelain",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=no",
                    "--untracked-files=all",
                ],
                |_| false,
                |count| count == 0,
            )?
        }
        "log" => match before.as_slice() {
            ["-1", "--format=%ct"] => fixed(&["-1", "--format=%ct"]),
            [count, "--format=%H|%s"] if log_count(count) && pathspecs.is_none() => {
                vec![ReadArg::Count(count), ReadArg::Option("--format=%H|%s")]
            }
            _ => return Err(GitArgsError::InvalidPayload),
        },
        "check-ignore" if before == ["--stdin", "-z"] => fixed(&["--stdin", "-z"]),
        "merge-base" => match before.as_slice() {
            [left, right] if revision(left) && revision(right) => {
                vec![ReadArg::Revision(left), ReadArg::Revision(right)]
            }
            ["--is-ancestor", left, right] if revision(left) && revision(right) => vec![
                ReadArg::Option("--is-ancestor"),
                ReadArg::Revision(left),
                ReadArg::Revision(right),
            ],
            _ => return Err(GitArgsError::InvalidPayload),
        },
        "rev-list" if pathspecs.is_some() => {
            mixed_arguments(&before, &[], revision, |count| count > 0)?
        }
        "diff-tree" => match before.as_slice() {
            [
                "--root",
                "--no-commit-id",
                "--name-only",
                "-r",
                "--no-renames",
                "-z",
                "--diff-merges=first-parent",
                value,
            ] if matches!(*value, "CHERRY_PICK_HEAD" | "REVERT_HEAD" | "REBASE_HEAD") => {
                let mut arguments = fixed(&[
                    "--root",
                    "--no-commit-id",
                    "--name-only",
                    "-r",
                    "--no-renames",
                    "-z",
                    "--diff-merges=first-parent",
                ]);
                arguments.push(ReadArg::Revision(value));
                arguments
            }
            _ => return Err(GitArgsError::InvalidPayload),
        },
        _ => return Err(GitArgsError::InvalidPayload),
    };
    Ok(ReadCommand {
        name,
        arguments,
        pathspecs,
    })
}

fn parse_rev_parse<'args>(args: &[&'args str]) -> Result<Vec<ReadArg<'args>>, GitArgsError> {
    let (options, value): (&[&'static str], _) = match args {
        ["--show-toplevel"] => (&["--show-toplevel"], None),
        ["--git-dir"] => (&["--git-dir"], None),
        ["--absolute-git-dir"] => (&["--absolute-git-dir"], None),
        ["--path-format=absolute", "--git-common-dir"] => {
            (&["--path-format=absolute", "--git-common-dir"], None)
        }
        ["--git-path", "rebase-merge", "--git-path", "rebase-apply"] => (
            &["--git-path", "rebase-merge", "--git-path", "rebase-apply"],
            None,
        ),
        ["-q", "--verify", value] if revision(value) => {
            (&["-q", "--verify", "--end-of-options"], Some(*value))
        }
        ["--verify", value] if revision(value) => (&["--verify", "--end-of-options"], Some(*value)),
        ["--verify", "--end-of-options", value] if !value.is_empty() => {
            (&["--verify", "--end-of-options"], Some(*value))
        }
        ["--verify", "--quiet", "--end-of-options", value] if !value.is_empty() => {
            (&["--verify", "--quiet", "--end-of-options"], Some(*value))
        }
        _ => return Err(GitArgsError::InvalidPayload),
    };
    let mut arguments = fixed(options);
    arguments.extend(value.map(ReadArg::Revision));
    Ok(arguments)
}

fn mixed_arguments<'args>(
    tokens: &[&'args str],
    allowed: &[&'static str],
    valid_revision: impl Fn(&str) -> bool,
    valid_count: impl FnOnce(usize) -> bool,
) -> Result<Vec<ReadArg<'args>>, GitArgsError> {
    let mut arguments = Vec::with_capacity(tokens.len());
    let mut revisions = 0;
    for &token in tokens {
        if let Some(option) = allowed.iter().copied().find(|option| *option == token) {
            arguments.push(ReadArg::Option(option));
        } else if valid_revision(token) {
            arguments.push(ReadArg::Revision(token));
            revisions += 1;
        } else {
            return Err(GitArgsError::InvalidPayload);
        }
    }
    if !valid_count(revisions) {
        return Err(GitArgsError::InvalidPayload);
    }
    Ok(arguments)
}

fn fixed<'args>(values: &[&'static str]) -> Vec<ReadArg<'args>> {
    values.iter().copied().map(ReadArg::Option).collect()
}

fn revision(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('-')
}

fn object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn log_count(value: &str) -> bool {
    value.strip_prefix('-').is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn parse_path_operand<'args>(
    arg: &'args str,
    remaining: &mut &'args [String],
) -> Result<PathOperand<'args>, GitArgsError> {
    let (option, inline) = arg
        .split_once('=')
        .map_or((arg, None), |(option, path)| (option, Some(path)));
    let kind = match option {
        "-C" => PathKind::ChangeDirectory,
        "--git-dir" => PathKind::GitDirectory,
        "--work-tree" => PathKind::WorkTree,
        _ => return Err(GitArgsError::InvalidPayload),
    };
    let raw_path = match inline {
        Some(path) => path,
        None => {
            let (path, rest) = remaining
                .split_first()
                .ok_or(GitArgsError::InvalidPayload)?;
            *remaining = rest;
            path
        }
    };
    Ok(PathOperand {
        kind,
        path: Path::new(raw_path),
    })
}

fn admit_absolute<'args>(
    admit: &mut impl FnMut(PathOperand<'args>, &Path) -> Option<PathBuf>,
    operand: PathOperand<'args>,
    cwd: &Path,
) -> Result<PathBuf, GitArgsError> {
    admit(operand, cwd)
        .filter(|path| path.is_absolute())
        .ok_or(GitArgsError::Outside)
}

fn forbidden(arg: &str) -> bool {
    let option = arg.split_once('=').map_or(arg, |(name, _)| name);
    matches!(
        option,
        "--output" | "--no-index" | "--ext-diff" | "--textconv" | "--open-files-in-pager"
    ) || ["-O", "--orderfile", "--exclude-from"]
        .into_iter()
        .any(|prefix| arg.starts_with(prefix))
}

fn clean_git_environment(
    inherited: impl IntoIterator<Item = (OsString, OsString)>,
) -> impl Iterator<Item = (OsString, OsString)> {
    inherited
        .into_iter()
        .filter(|(name, _)| !name.as_encoded_bytes().starts_with(b"GIT_"))
        .chain([(OsString::from("GIT_OPTIONAL_LOCKS"), OsString::from("0"))])
}
