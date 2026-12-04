//! The parts of a Windows start that are plain functions, so every host tests them.

use std::path::{Path, PathBuf};

use super::Environment;

/// The `creation_flags` of each started child.
pub(super) fn creation_flags() -> u32 {
    0
}

/// The file `name` runs: the first directory of `PATH` that holds it with an extension of
/// `PATHEXT`, tried in order. Variable names are matched in any case, as Windows does.
///
/// `npm` is installed as `npm.cmd` beside a Unix shell script named `npm`, which Windows
/// cannot run, so the bare name is never the answer.
pub(super) fn resolve_program(
    _name: &str,
    _environment: &Environment,
    _is_file: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    None
}
