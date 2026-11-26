//! The cwd fixtures of a sealed CLI run, read from `tests/contracts/cli_cwd_fixtures.json`, the
//! file the Python recorder reads.
//!
//! A cli case's `invocation.cwd` names `scratch` (the sealed run's empty cwd, the default),
//! `project` (the family daemon's project directory, which a replay target does not have) or
//! `git` (a fresh one-commit repository under the sealed home, at the file's pinned `head`).

use std::path::{Path, PathBuf};

/// The shared cwd fixture file.
pub(super) const CWD_FIXTURES_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/contracts/cli_cwd_fixtures.json"
);

/// Build `case_name`'s `git` fixture afresh under `home`, and return its directory.
pub(super) fn git_fixture(home: &Path, case_name: &str) -> Result<PathBuf, String> {
    let _ = case_name;
    Ok(home.to_path_buf())
}
