//! Argument validation and command preparation for the node's `checkout.read`.

use std::ffi::OsString;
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

enum GlobalArg<'args> {
    Flag(&'args str),
    DisableFsmonitor,
    Path(PathOperand<'args>),
}

pub(super) struct GitArgs<'args> {
    globals: Vec<GlobalArg<'args>>,
    command_args: &'args [String],
}

impl<'args> GitArgs<'args> {
    pub(super) fn parse(args: &'args [String]) -> Result<Self, GitArgsError> {
        if args.iter().any(|arg| arg.contains('\0') || forbidden(arg)) {
            return Err(GitArgsError::InvalidPayload);
        }

        let mut globals = Vec::new();
        let mut remaining = args;
        while let Some((arg, tail)) = remaining.split_first() {
            let global = match arg.as_str() {
                "rev-parse" | "diff" | "ls-files" | "ls-tree" | "status" | "log"
                | "check-ignore" | "merge-base" | "rev-list" => {
                    check_read_arguments(remaining)?;
                    return Ok(Self {
                        globals,
                        command_args: remaining,
                    });
                }
                "--literal-pathspecs" | "--no-optional-locks" | "--no-pager" => {
                    remaining = tail;
                    GlobalArg::Flag(arg)
                }
                "-c" => {
                    let (value, tail) = tail.split_first().ok_or(GitArgsError::InvalidPayload)?;
                    if value != "core.fsmonitor=false" {
                        return Err(GitArgsError::InvalidPayload);
                    }
                    remaining = tail;
                    GlobalArg::DisableFsmonitor
                }
                _ => {
                    remaining = tail;
                    GlobalArg::Path(parse_path_operand(arg, &mut remaining)?)
                }
            };
            globals.push(global);
        }
        Err(GitArgsError::InvalidPayload)
    }

    /// Returns the global path operands in wire order. Parsing does not admit a path.
    pub(super) fn path_operands(&self) -> impl Iterator<Item = PathOperand<'args>> + '_ {
        self.globals.iter().filter_map(|arg| match arg {
            GlobalArg::Path(operand) => Some(*operand),
            _ => None,
        })
    }

    /// Prepare a command for a node-selected executable and a proven initial directory.
    /// The caller supplies and retains the path proofs through execution. The admission
    /// callback returns the absolute path to use or declines the operand.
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
        for global in &self.globals {
            match global {
                GlobalArg::Flag(flag) => {
                    command.arg(flag);
                }
                GlobalArg::DisableFsmonitor => {
                    command.args(["-c", "core.fsmonitor=false"]);
                }
                GlobalArg::Path(operand) => {
                    let option = match operand.kind {
                        PathKind::ChangeDirectory => continue,
                        PathKind::GitDirectory => "--git-dir",
                        PathKind::WorkTree => "--work-tree",
                        PathKind::Pathspec { .. } => continue,
                    };
                    command
                        .arg(option)
                        .arg(admit_absolute(&mut admit, *operand, &cwd)?);
                }
            }
        }
        command
            .current_dir(cwd)
            .args(self.command_args)
            .env_clear()
            .envs(clean_git_environment(std::env::vars_os()));
        Ok(command)
    }
}

fn check_read_arguments(_args: &[String]) -> Result<(), GitArgsError> {
    Err(GitArgsError::InvalidPayload)
}

fn parse_path_operand<'args>(
    arg: &'args str,
    remaining: &mut &'args [String],
) -> Result<PathOperand<'args>, GitArgsError> {
    let (option, inline) = arg
        .split_once('=')
        .map_or((arg, None), |(option, path)| (option, Some(path)));
    let kind = match option {
        "-C" if inline.is_none() => PathKind::ChangeDirectory,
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
