//! The macOS signer for staged managed binaries, and the optional `codesign_identity` it uses.
//!
//! Unset, null or a missing bootstrap.yaml means ad-hoc signing. Any other refusal fails
//! closed with a fixed kind, and no message, log line or `Debug` output ever carries the
//! identity or the file's bytes. Python's twin is `gobby.config.codesign`.

use std::fmt;
use std::path::Path;
use std::process::{Command, Output};

use crate::installed_set::ProbeError;

#[cfg(all(test, unix))]
mod tests;

/// The longest accepted identity, in code points (Python's `MAX_IDENTITY_CHARS`).
pub const MAX_IDENTITY_CHARS: usize = 256;

/// Why bootstrap.yaml's `codesign_identity` was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityRefusal {
    NotString,
    Empty,
    ControlCharacter,
    LeadingDash,
    TooLong,
    Unreadable,
}

impl IdentityRefusal {
    /// The fixed token, shared with Python's `RefusalKind`.
    pub fn token(self) -> &'static str {
        match self {
            Self::NotString => "not_string",
            Self::Empty => "empty",
            Self::ControlCharacter => "control_character",
            Self::LeadingDash => "leading_dash",
            Self::TooLong => "too_long",
            Self::Unreadable => "unreadable",
        }
    }
}

impl fmt::Display for IdentityRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "bootstrap.yaml codesign_identity refused: {}",
            self.token()
        )
    }
}

/// A validated signing identity. Its `Debug` never shows the value.
#[derive(Clone, PartialEq, Eq)]
pub struct CodesignIdentity(String);

impl CodesignIdentity {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// An identity taken as already validated, for tests outside this module.
    #[cfg(test)]
    pub(crate) fn for_tests(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl fmt::Debug for CodesignIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CodesignIdentity(<redacted>)")
    }
}

/// Read the identity from `path`, or `None` for ad-hoc signing.
pub fn read_codesign_identity(path: &Path) -> Result<Option<CodesignIdentity>, IdentityRefusal> {
    let _ = path;
    unimplemented!("RED: #26814")
}

/// As [`read_codesign_identity`], requiring `owner` as the file's uid.
#[cfg(unix)]
pub(super) fn read_for_owner(
    path: &Path,
    owner: u32,
) -> Result<Option<CodesignIdentity>, IdentityRefusal> {
    let _ = (path, owner);
    unimplemented!("RED: #26814")
}

/// Sign a staged copy: ad-hoc for `None`, else with the identity, through `run`.
pub(super) fn sign_with(
    path: &Path,
    identity: Option<&CodesignIdentity>,
    run: impl FnOnce(Command) -> Result<Output, ProbeError>,
) -> Result<(), String> {
    let _ = (path, identity, run);
    unimplemented!("RED: #26814")
}
