//! The managed launch grant of Python's `runtime_grants/launch.py`: the private `grant.json` a
//! managed child reads (`write_grant_file`, :28-64), its rewrite to a signed successor
//! credential (`rewrite_managed_grant_file`, :67-113, bound as the credential manager's launch
//! grant rewriter at runner_init/servers.py:631-652), and the launch envelope with its
//! run-scoped capability token (`materialize_managed_launch`, :116-146; the token is
//! `_issue_grant_capability`, :149-183, in `capability.rs`).
//!
//! Errors carry no path content or payload: the grant names the scoped DSN and the datastore
//! secrets, and the envelope holds the capability token.

use std::collections::BTreeMap;
#[cfg(unix)]
use std::collections::HashMap;
#[cfg(unix)]
use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::fs::{self, File};
use std::io;
#[cfg(unix)]
use std::io::Read as _;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt as _;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use gobby_core::grant::GrantBundle;
#[cfg(unix)]
use gobby_core::grant::presentation::sign_grant;
#[cfg(unix)]
use gobby_core::grant::{GrantDeployment, PostgresCapability, PrincipalKind};
#[cfg(unix)]
use gobby_core::json::{CANONICAL, Json, dumps};
#[cfg(unix)]
use serde_json::Value;
use uuid::Uuid;

#[cfg(unix)]
use super::bootstrap::{make_directory, replace_private_file};
#[cfg(unix)]
use super::capability::{AGENT_TOKEN_MAX_TTL_SECONDS, issue_grant_capability, unix_seconds};

#[cfg(unix)]
const GRANT_FILE: &str = "grant.json";

/// Python's refusals in `rewrite_managed_grant_file` and `_issue_grant_capability`, with their
/// messages, and the write failures. No variant holds a path, a DSN or a token.
#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    /// The existing envelope has a group or other mode bit (launch.py:82-83).
    #[error("managed capability envelope is not private")]
    NotPrivate,
    /// The envelope's principal is another execution (launch.py:85-86).
    #[error("managed launch grant execution identity does not match credential")]
    ExecutionMismatch,
    /// The envelope carries a token and no signing key is available (launch.py:111).
    #[error("managed capability renewal signing key is unavailable")]
    SigningKeyUnavailable,
    /// The signing key is empty (`_issue_managed_api_token`, local_token.py:269-270).
    #[error("signing_key_unavailable")]
    EmptySigningKey,
    /// A principal lacks the identity its token kind binds (launch.py:153, :164, :174), or the
    /// grant names no machine (local_token.py:273).
    #[error("{0}")]
    MissingIdentity(&'static str),
    /// The launch deadline is not a finite number in range, or the token expiry overflows.
    /// Python raises its own `int()` error for a non-finite deadline.
    #[error("managed launch token deadline is out of range")]
    Deadline,
    /// A token or grant instant is before the epoch.
    #[error("managed launch clock is out of range")]
    Clock,
    /// Signing the grant or the token failed.
    #[error("managed launch grant signing failed")]
    Signing,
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
///
/// The bytes are Python's `json.dumps(payload, sort_keys=True, separators=(",", ":")) + "\n"`
/// over the grant's `model_dump_canonical` with the token added, `ensure_ascii` included. The
/// native `GrantBundle` has no `managed_api_token` field, so Python's fallback to
/// `grant.managed_api_token` (launch.py:44-45) is the caller's: the token read from an envelope
/// is passed here.
#[cfg(unix)]
pub fn write_grant_file(
    path: &Path,
    grant: &GrantBundle,
    managed_api_token: Option<&str>,
) -> Result<PathBuf, LaunchError> {
    // pathlib's parent of a bare file name is `.`.
    let directory = match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
        Some(parent) => parent,
        None => return Err(LaunchError::Io(io::ErrorKind::InvalidInput)),
    };
    make_directory(directory, true).map_err(io_error)?;
    let value = serde_json::to_value(grant).map_err(|_| LaunchError::Malformed)?;
    let mut payload = Json::from(&value);
    if let (Json::Object(members), Some(token)) = (&mut payload, managed_api_token) {
        members.push(("managed_api_token".to_owned(), Json::Str(token.to_owned())));
    }
    let mut bytes = dumps(&payload, CANONICAL).map_err(|_| LaunchError::Malformed)?;
    bytes.push('\n');
    replace_private_file(path, ".grant-", bytes.as_bytes()).map_err(io_error)?;
    Ok(path.to_path_buf())
}

/// `rewrite_managed_grant_file`: the launch grant at `path` re-signed with the successor
/// credential. `signing_key` is the daemon's capability signing key, read by the caller; it is
/// used, and required, only when the envelope carries a capability token, which is re-minted
/// at `now`.
///
/// Python's order: the open file's mode is checked before it is parsed (launch.py:82-83), the
/// principal's execution before anything is built (:85-86), the key only for an envelope with a
/// token (:108-111), and the file is replaced only after every check passed.
#[cfg(unix)]
pub fn rewrite_managed_grant_file(
    path: &Path,
    rewrite: &GrantRewrite<'_>,
    signing_key: Option<&[u8]>,
    now: SystemTime,
) -> Result<PathBuf, LaunchError> {
    let mut file = File::open(path).map_err(io_error)?;
    if file.metadata().map_err(io_error)?.permissions().mode() & 0o077 != 0 {
        return Err(LaunchError::NotPrivate);
    }
    let mut raw = Vec::new();
    file.read_to_end(&mut raw).map_err(io_error)?;
    drop(file);
    let (grant, token) = parse_envelope(&raw)?;
    // Python compares the principal's text with `str(managed_execution_id)`.
    if grant.principal.execution_id.as_deref()
        != Some(rewrite.managed_execution_id.to_string().as_str())
    {
        return Err(LaunchError::ExecutionMismatch);
    }
    let expires_at = unix_seconds(rewrite.expires_at)?;
    let mut unsigned = grant;
    unsigned.deployment = GrantDeployment {
        token: rewrite.deployment_token.to_owned(),
        fencing_epoch: rewrite.fencing_epoch,
    };
    unsigned.capabilities.postgres = PostgresCapability::Direct {
        dsn: rewrite.scoped_dsn.to_owned(),
        role_name: rewrite.role_name.to_owned(),
        credential_generation: i64::from(rewrite.credential_generation),
        valid_until: expires_at,
    };
    unsigned.issued_at = unix_seconds(rewrite.issued_at)?;
    unsigned.expires_at = expires_at;
    let token = match (token, signing_key) {
        (None, _) => None,
        (Some(_), None) => return Err(LaunchError::SigningKeyUnavailable),
        (Some(_), Some(key)) => Some(issue_grant_capability(
            &unsigned,
            key,
            AGENT_TOKEN_MAX_TTL_SECONDS,
            now,
        )?),
    };
    let signed = sign_grant(&unsigned, rewrite.signing_secret.as_bytes())
        .map_err(|_| LaunchError::Signing)?;
    write_grant_file(path, &signed, token.as_deref())
}

/// `materialize_managed_launch`: `<dest_dir>/grant.json` with a run-scoped capability token
/// matching the grant's principal, and the child's environment overlay. The token is minted
/// first, and the environment's paths are read as text before the write, so a refused
/// principal or a path that is not UTF-8 leaves the filesystem untouched.
#[cfg(unix)]
pub fn materialize_managed_launch(
    request: &LaunchRequest<'_>,
) -> Result<ManagedLaunch, LaunchError> {
    let grant = request.grant;
    let token = issue_grant_capability(
        grant,
        request.signing_key,
        request.deadline_seconds,
        request.now,
    )?;
    let grant_path = request.dest_dir.join(GRANT_FILE);
    let bootstrap = path_text(&grant_path)?;
    let home = path_text(&resolve(request.home)?)?;
    let gobby_home = path_text(&resolve(request.gobby_home)?)?;
    let grant_path = write_grant_file(&grant_path, grant, Some(&token))?;
    let mut env = BTreeMap::from([
        ("HOME".to_owned(), home),
        ("GOBBY_HOME".to_owned(), gobby_home),
        ("GOBBY_MANAGED_EXECUTION_BOOTSTRAP".to_owned(), bootstrap),
        (
            "GOBBY_PROJECT_ID".to_owned(),
            grant.principal.project_id.clone(),
        ),
    ]);
    // The native token reader binds the private envelope to this child identity. Maintenance
    // has an execution owner but no session or checkout.
    let owner_key = if grant.principal.kind == PrincipalKind::AgentRun {
        "GOBBY_AGENT_RUN_ID"
    } else {
        "GOBBY_MANAGED_EXECUTION_ID"
    };
    if let Some(execution) = &grant.principal.execution_id {
        env.insert(owner_key.to_owned(), execution.clone());
    }
    if let Some(session) = &grant.principal.session_id {
        env.insert("GOBBY_SESSION_ID".to_owned(), session.clone());
    }
    Ok(ManagedLaunch { grant_path, env })
}

/// `GrantBundle.model_validate_json` of an envelope: the grant and its `managed_api_token`. A
/// string token, empty included, is a token (Python tests `is not None`); null or absent is
/// none; any other value, like any invalid grant, is malformed. The checksum is not verified,
/// as Python's model validation does not verify it.
#[cfg(unix)]
fn parse_envelope(raw: &[u8]) -> Result<(GrantBundle, Option<String>), LaunchError> {
    let mut envelope: Value = serde_json::from_slice(raw).map_err(|_| LaunchError::Malformed)?;
    let token = match envelope
        .as_object_mut()
        .and_then(|members| members.remove("managed_api_token"))
    {
        None | Some(Value::Null) => None,
        Some(Value::String(token)) => Some(token),
        Some(_) => return Err(LaunchError::Malformed),
    };
    let grant = serde_json::from_value(envelope).map_err(|_| LaunchError::Malformed)?;
    Ok((grant, token))
}

/// `Path.resolve()`, which is `os.path.realpath(strict=False)` (posixpath.py): each name joins
/// the path resolved so far, a symbolic link is replaced by its target resolved the same way,
/// `..` drops the last resolved name, and a name that cannot be read is kept as written, so the
/// existing prefix of a missing path resolves. A link met again while it is being resolved is a
/// loop and is kept as written.
#[cfg(unix)]
pub(super) fn resolve(path: &Path) -> Result<PathBuf, LaunchError> {
    /// A name still to resolve, or the end of a link's target, which caches the link.
    enum Part {
        Name(OsString),
        Resolved(PathBuf),
    }
    fn names(path: &Path) -> impl DoubleEndedIterator<Item = Part> + '_ {
        path.as_os_str()
            .as_bytes()
            .split(|byte| *byte == b'/')
            .map(|name| Part::Name(OsStr::from_bytes(name).to_os_string()))
    }

    let mut resolved = if path.is_absolute() {
        PathBuf::from("/")
    } else {
        std::env::current_dir().map_err(io_error)?
    };
    let mut rest: Vec<Part> = names(path).rev().collect();
    // A link mapped to `None` is still being resolved.
    let mut seen: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    while let Some(part) = rest.pop() {
        let name = match part {
            Part::Resolved(link) => {
                seen.insert(link, Some(resolved.clone()));
                continue;
            }
            Part::Name(name) => name,
        };
        if name.is_empty() || name == "." {
            continue;
        }
        if name == ".." {
            resolved.pop();
            continue;
        }
        let candidate = resolved.join(&name);
        let is_link = fs::symlink_metadata(&candidate)
            .is_ok_and(|metadata| metadata.file_type().is_symlink());
        if !is_link {
            resolved = candidate;
            continue;
        }
        match seen.get(&candidate) {
            Some(Some(target)) => {
                resolved = target.clone();
                continue;
            }
            Some(None) => {
                resolved = candidate;
                continue;
            }
            None => {}
        }
        let Ok(target) = fs::read_link(&candidate) else {
            resolved = candidate;
            continue;
        };
        if target.is_absolute() {
            resolved = PathBuf::from("/");
        }
        seen.insert(candidate.clone(), None);
        rest.push(Part::Resolved(candidate));
        rest.extend(names(&target).rev());
    }
    Ok(resolved)
}

/// `str(path)` for an environment value; a path that is not UTF-8 is refused.
#[cfg(unix)]
fn path_text(path: &Path) -> Result<String, LaunchError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or(LaunchError::Io(io::ErrorKind::InvalidData))
}

#[cfg(unix)]
fn io_error(error: io::Error) -> LaunchError {
    LaunchError::Io(error.kind())
}

/// Refuse to write a managed grant when private file publication is unavailable.
#[cfg(not(unix))]
pub fn write_grant_file(
    _path: &Path,
    _grant: &GrantBundle,
    _managed_api_token: Option<&str>,
) -> Result<PathBuf, LaunchError> {
    Err(LaunchError::Io(io::ErrorKind::Unsupported))
}

/// Refuse to read or rewrite a grant when its private permissions cannot be verified.
#[cfg(not(unix))]
pub fn rewrite_managed_grant_file(
    _path: &Path,
    _rewrite: &GrantRewrite<'_>,
    _signing_key: Option<&[u8]>,
    _now: SystemTime,
) -> Result<PathBuf, LaunchError> {
    Err(LaunchError::Io(io::ErrorKind::Unsupported))
}

/// Refuse to materialize a launch grant when private file publication is unavailable.
#[cfg(not(unix))]
pub fn materialize_managed_launch(
    _request: &LaunchRequest<'_>,
) -> Result<ManagedLaunch, LaunchError> {
    Err(LaunchError::Io(io::ErrorKind::Unsupported))
}

#[cfg(not(unix))]
pub(super) fn resolve(_path: &Path) -> Result<PathBuf, LaunchError> {
    Err(LaunchError::Io(io::ErrorKind::Unsupported))
}
