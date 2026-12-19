//! The macOS signer for staged managed binaries, and the optional `codesign_identity` it uses.
//!
//! Unset, null or a missing bootstrap.yaml means ad-hoc signing. Any other refusal fails
//! closed with a fixed kind, and no message, log line or `Debug` output ever carries the
//! identity or the file's bytes. Python's twin is `gobby.config.codesign`.

use std::fmt;
use std::io;
use std::path::Path;
use std::process::{Command, Output};

use super::stage::COMPANION_MEMBERS;
use crate::installed_set::{ProbeError, SET_MEMBERS, exit_code};

#[cfg(unix)]
mod events;
#[cfg(unix)]
mod identity;
#[cfg(all(test, unix))]
mod tests;

/// The absolute codesign path; `PATH` is never consulted.
const CODESIGN: &str = "/usr/bin/codesign";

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
///
/// The file must be a regular file the effective user owns, with no group or other bits, of
/// at most [`OUTPUT_LIMIT`](crate::installed_set::OUTPUT_LIMIT) bytes, opened without
/// following a link or blocking.
#[cfg(unix)]
pub fn read_codesign_identity(path: &Path) -> Result<Option<CodesignIdentity>, IdentityRefusal> {
    // SAFETY: geteuid has no preconditions.
    read_for_owner(path, unsafe { libc::geteuid() })
}

/// As [`read_codesign_identity`], requiring `owner` as the file's uid.
#[cfg(unix)]
pub(super) fn read_for_owner(
    path: &Path,
    owner: u32,
) -> Result<Option<CodesignIdentity>, IdentityRefusal> {
    identity::read_for_owner(path, owner)
}

/// The identity for a promotion on this machine, read once from bootstrap.yaml on macOS.
///
/// Elsewhere nothing is signed, so there is nothing to read. A home that cannot be resolved
/// is refused, because the key's absence cannot be told from a missing file there.
pub fn resolve_codesign_identity() -> Result<Option<CodesignIdentity>, IdentityRefusal> {
    #[cfg(target_os = "macos")]
    {
        let path = crate::bootstrap::bootstrap_path().ok_or(IdentityRefusal::Unreadable)?;
        read_codesign_identity(&path)
    }
    #[cfg(not(target_os = "macos"))]
    Ok(None)
}

/// Sign a staged copy: ad-hoc for `None`, else with the identity, through `run`.
///
/// Ad-hoc signing is unchanged: a missing codesign skips it. An identity signs once, with no
/// retry and no ad-hoc fallback, and a failure names the member and the exit code only,
/// because codesign's output may echo the identity.
pub(super) fn sign_with(
    path: &Path,
    identity: Option<&CodesignIdentity>,
    run: impl FnOnce(Command) -> Result<Output, ProbeError>,
) -> Result<(), String> {
    let mut command = Command::new(CODESIGN);
    let Some(identity) = identity else {
        command.args(["-f", "-s", "-"]).arg(path);
        return match run(command) {
            Ok(output) if output.status.success() => Ok(()),
            Ok(output) => Err(format!(
                "ad-hoc signing failed (exit {})",
                exit_code(output.status)
            )),
            Err(ProbeError::Launch(error)) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(ProbeError::Launch(error)) => {
                Err(format!("ad-hoc signing could not start: {error}"))
            }
            Err(ProbeError::Wait(error)) => Err(format!("ad-hoc signing wait failed: {error}")),
            Err(ProbeError::TimedOut | ProbeError::OutputTimedOut) => {
                Err("ad-hoc signing timed out after 30 seconds".into())
            }
        };
    };
    let member = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| SET_MEMBERS.contains(name) || COMPANION_MEMBERS.contains(name))
        .filter(|name| {
            name.bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
        .ok_or_else(|| "identity signing refused: unknown_member".to_owned())?;
    command
        .arg("-f")
        .arg("-s")
        .arg(identity.as_str())
        .arg("-i")
        .arg(format!("com.gobby.{member}"))
        .arg(path);
    match run(command) {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => Err(format!(
            "{member}: identity signing failed (exit {})",
            exit_code(output.status)
        )),
        Err(ProbeError::TimedOut | ProbeError::OutputTimedOut) => {
            Err(format!("{member}: identity signing refused: timeout"))
        }
        Err(ProbeError::Launch(error)) if error.kind() == io::ErrorKind::NotFound => Err(format!(
            "{member}: identity signing refused: codesign_unavailable"
        )),
        Err(ProbeError::Launch(_) | ProbeError::Wait(_)) => {
            Err(format!("{member}: identity signing refused: launch_failed"))
        }
    }
}
