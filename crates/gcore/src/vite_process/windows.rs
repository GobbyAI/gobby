//! The parts of a Windows start that are plain functions, so every host tests them.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::Environment;

/// What Windows uses without a `PATHEXT`.
const DEFAULT_EXTENSIONS: &str = ".COM;.EXE;.BAT;.CMD";

/// The `creation_flags` of each started child.
pub(super) fn creation_flags() -> u32 {
    // `windows-sys` is there on Windows only.
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;

    CREATE_NEW_PROCESS_GROUP
}

/// The file `name` runs: the first directory of `PATH` that holds it with an extension of
/// `PATHEXT`, tried in order. Variable names are matched in any case, as Windows does.
///
/// `npm` is installed as `npm.cmd` beside a Unix shell script named `npm`, which Windows
/// cannot run, so the bare name is never the answer.
pub(super) fn resolve_program(
    name: &str,
    environment: &Environment,
    is_file: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let variable = |wanted: &str| -> Option<&OsStr> {
        environment
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
            .map(|(_, value)| value.as_os_str())
    };
    let names: Vec<String> = variable("PATHEXT")
        .unwrap_or(OsStr::new(DEFAULT_EXTENSIONS))
        .to_string_lossy()
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(|extension| format!("{name}{extension}"))
        .collect();

    std::env::split_paths(variable("PATH")?)
        // An empty entry would be the current directory.
        .filter(|directory| !directory.as_os_str().is_empty())
        .flat_map(|directory| names.iter().map(move |name| directory.join(name)))
        .find(|path| is_file(path))
}
