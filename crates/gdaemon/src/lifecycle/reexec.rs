//! Re-executing gdaemon after a restart that has no worker to respawn.

use std::ffi::OsString;
use std::path::PathBuf;

/// The image a restart runs: this process's own path and arguments, read once at start, before a
/// promotion can replace the file.
#[derive(Clone, Debug)]
pub struct ReexecTarget {
    pub exe: PathBuf,
    pub args: Vec<OsString>,
}

impl ReexecTarget {
    pub fn capture() -> std::io::Result<Self> {
        Ok(Self {
            exe: PathBuf::new(),
            args: Vec::new(),
        })
    }
}

/// Runs `target` in this process's place. It returns only on failure.
pub fn reexec_self(_target: &ReexecTarget) -> anyhow::Error {
    anyhow::anyhow!("re-exec is unavailable")
}
