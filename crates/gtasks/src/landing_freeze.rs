//! The landing freeze stored at `<git-common-dir>/gobby/landing-freeze.json`
//! (`tasks/landing_policy.py`).

use std::io;
use std::path::{Path, PathBuf};

/// The reason reported for a freeze file that cannot be read or parsed.
pub const UNREADABLE_FREEZE_REASON: &str = "unreadable landing freeze file";

/// The stored landing freeze.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandingFreeze {
    pub on: bool,
    pub reason: String,
    pub set_by_session_id: Option<String>,
    pub set_at: Option<String>,
    /// The task whose claim holder alone may change or clear the freeze, when bound.
    pub task_id: Option<String>,
}

/// A freeze to store: the new state, why, the session setting it and the task it is bound to.
#[derive(Debug, Clone, Copy)]
pub struct FreezeRequest<'a> {
    pub on: bool,
    pub reason: &'a str,
    pub session_id: &'a str,
    pub task_id: Option<&'a str>,
}

/// The freeze file of the repository that owns `git_common_dir`.
pub fn freeze_path(_git_common_dir: &Path) -> PathBuf {
    PathBuf::new()
}

/// Reads the freeze. A missing file is off; an unreadable or malformed one is on.
pub fn read_freeze(_git_common_dir: &Path) -> LandingFreeze {
    LandingFreeze {
        on: false,
        reason: "landing freeze read is not implemented".to_owned(),
        set_by_session_id: None,
        set_at: None,
        task_id: None,
    }
}

/// Stores the freeze, stamped with the current time, and returns it.
pub fn write_freeze(
    _git_common_dir: &Path,
    _request: FreezeRequest<'_>,
) -> io::Result<LandingFreeze> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "landing freeze write is not implemented",
    ))
}
