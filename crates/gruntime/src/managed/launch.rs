//! The managed launch grant of Python's `runtime_grants/launch.py`: the private `grant.json` a
//! managed child reads (`write_grant_file`, :28-64), its rewrite to a signed successor
//! credential (`rewrite_managed_grant_file`, :67-113, bound as the credential manager's launch
//! grant rewriter at runner_init/servers.py:631-652), and the launch envelope with its
//! run-scoped capability token (`materialize_managed_launch` and `_issue_grant_capability`,
//! :116-183).
//!
//! Errors carry no path content or payload: the grant names the scoped DSN and the datastore
//! secrets, and the envelope holds the capability token.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use gobby_core::grant::GrantBundle;
use uuid::Uuid;

/// Python's refusals in `rewrite_managed_grant_file` and `_issue_grant_capability`, with their
/// messages, and the write failures. No variant holds a path, a DSN or a token.
#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    /// The existing envelope has a group or other mode bit (launch.py:81-82).
    #[error("managed capability envelope is not private")]
    NotPrivate,
    /// The envelope's principal is another execution (launch.py:84-85).
    #[error("managed launch grant execution identity does not match credential")]
    ExecutionMismatch,
    /// The envelope carries a token and no signing key is available (launch.py:107-109).
    #[error("managed capability renewal signing key is unavailable")]
    SigningKeyUnavailable,
    /// A principal lacks the identity its token kind binds (launch.py:152-173).
    #[error("{0}")]
    MissingIdentity(&'static str),
    /// The envelope does not hold a valid grant.
    #[error("managed launch grant is malformed")]
    Malformed,
    /// Creating, writing, syncing or renaming the envelope failed.
    #[error("managed launch grant write failed: {0:?}")]
    Io(io::ErrorKind),
}

/// Python's `ManagedLaunch`: the written envelope and the child's environment overlay.
/// `env` names the envelope path and identities only, never the token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedLaunch {
    pub grant_path: PathBuf,
    pub env: BTreeMap<String, String>,
}

/// The arguments of Python's `materialize_managed_launch`, plus the ambient state it reads: the
/// capability token clock (`time.time()`), `Path.home()` and `get_gobby_home()`. The signing
/// key makes the type unfit for `Debug`.
#[derive(Clone, Copy)]
pub struct LaunchRequest<'a> {
    pub grant: &'a GrantBundle,
    pub dest_dir: &'a Path,
    pub signing_key: &'a [u8],
    pub deadline_seconds: f64,
    pub now: SystemTime,
    pub home: &'a Path,
    pub gobby_home: &'a Path,
}

/// The successor credential `rewrite_managed_grant_file` writes into a launch grant. The DSN
/// holds the role password and the secret signs the grant, so the type has no `Debug`.
#[derive(Clone, Copy)]
pub struct GrantRewrite<'a> {
    pub managed_execution_id: Uuid,
    pub scoped_dsn: &'a str,
    pub role_name: &'a str,
    pub credential_generation: i32,
    pub issued_at: SystemTime,
    pub expires_at: SystemTime,
    pub deployment_token: &'a str,
    pub fencing_epoch: i64,
    pub signing_secret: &'a str,
}

/// `write_grant_file`: the grant and, when given, its `managed_api_token`, atomically replaced
/// at `path` with mode 0600 in a directory made 0700 when absent.
pub fn write_grant_file(
    path: &Path,
    grant: &GrantBundle,
    managed_api_token: Option<&str>,
) -> Result<PathBuf, LaunchError> {
    let _ = (path, grant, managed_api_token);
    Err(LaunchError::Io(io::ErrorKind::Unsupported))
}

/// `rewrite_managed_grant_file`: the launch grant at `path` re-signed with the successor
/// credential. `signing_key` is the daemon's capability signing key, read by the caller; it is
/// used, and required, only when the envelope carries a capability token, which is re-minted
/// at `now`.
pub fn rewrite_managed_grant_file(
    path: &Path,
    rewrite: &GrantRewrite<'_>,
    signing_key: Option<&[u8]>,
    now: SystemTime,
) -> Result<PathBuf, LaunchError> {
    let _ = (path, rewrite, signing_key, now);
    Err(LaunchError::Io(io::ErrorKind::Unsupported))
}

/// `materialize_managed_launch`: `<dest_dir>/grant.json` with a run-scoped capability token
/// matching the grant's principal, and the child's environment overlay.
pub fn materialize_managed_launch(
    request: &LaunchRequest<'_>,
) -> Result<ManagedLaunch, LaunchError> {
    let _ = request;
    Err(LaunchError::Io(io::ErrorKind::Unsupported))
}
