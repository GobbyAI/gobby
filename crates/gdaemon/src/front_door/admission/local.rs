//! The break-glass caller class and the session-selector refusal, as Python's
//! `AuthService.break_glass_admits` and `_machine_bearer_selects_session` decide them.
//!
//! Break-glass is a plain HTTP request from a loopback socket peer whose first
//! `X-Gobby-Break-Glass` value equals the credential in the Gobby home's `break_glass`
//! file. The file is read again for every request and is trusted only as an owner-only
//! regular file reached without following a symlink. The peer is the one gdaemon observed
//! on the socket, never a forwarding header.
//!
//! A request that carries any of the four session selector headers beside a resolved API
//! key (the machine key included), break-glass, or a bearer token that is exactly the
//! machine key is refused with 403 `session_requires_bound_credential`, because none of
//! them names a session.

use std::borrow::Cow;
use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use gobby_core::admission::Refusal;
use gobby_core::bootstrap::parse_hub_database_bootstrap;
use gobby_core::session_credential::SESSION_SELECTOR_HEADERS;

use super::browser::constant_time_eq;
#[cfg(unix)]
use super::cookie::py_strip;
use super::cookie::{bearer_token, latin1};

/// The deadline on reading the bootstrap file for the machine key.
const MACHINE_KEY_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// The credential file's name in the Gobby home (`utils/break_glass.py`).
pub(super) const BREAK_GLASS_FILENAME: &str = "break_glass";

/// The header that presents the credential.
pub(super) const BREAK_GLASS_HEADER: &str = "x-gobby-break-glass";

/// Python's code and message for a session selector beside an unbound credential.
const SESSION_REQUIRES_BOUND_CREDENTIAL: &str = "session_requires_bound_credential";
const SESSION_REQUIRES_BOUND_CREDENTIAL_MESSAGE: &str =
    "Session selection requires a credential bound to that session";

/// The parts of a request the break-glass decision reads.
pub struct BreakGlassRequest<'a> {
    /// The socket peer gdaemon observed, if one was recorded.
    pub peer: Option<IpAddr>,
    /// Whether the request is a WebSocket upgrade, which break-glass never admits.
    pub websocket: bool,
    /// The request headers.
    pub headers: &'a HeaderMap,
}

/// Whether `request` is break-glass against the credential in `gobby_home`.
pub fn break_glass_admits(gobby_home: &Path, request: &BreakGlassRequest<'_>) -> bool {
    if !break_glass_eligible(request.peer, request.websocket) {
        return false;
    }
    // Starlette's `headers.get` reads the first value, decoded as latin-1.
    let Some(presented) = request.headers.get(BREAK_GLASS_HEADER).map(latin1) else {
        return false;
    };
    let Some(credential) = read_credential(&gobby_home.join(BREAK_GLASS_FILENAME)) else {
        return false;
    };
    !credential.is_empty() && constant_time_eq(credential.as_bytes(), presented.as_bytes())
}

/// Whether a request could be break-glass before its credential is read: a loopback
/// socket peer, and never a WebSocket upgrade.
pub(super) fn break_glass_eligible(peer: Option<IpAddr>, websocket: bool) -> bool {
    // Python's `is_loopback_host` on the peer: an IPv4-mapped loopback address counts.
    !websocket && peer.is_some_and(|peer| peer.to_canonical().is_loopback())
}

/// The stripped credential, read from the same inode that was checked: an owner-only
/// regular file opened without following a symlink, so a FIFO never blocks the open.
/// Any failure, a non-UTF-8 file included, reads as no credential.
#[cfg(unix)]
fn read_credential(path: &Path) -> Option<String> {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    use gobby_core::break_glass::MAX_BYTES;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    // SAFETY: `getuid` takes no arguments, touches no memory and cannot fail.
    let owner_uid = unsafe { libc::getuid() };
    if !metadata.file_type().is_file()
        || metadata.mode() & 0o077 != 0
        || metadata.uid() != owner_uid
        || metadata.len() > MAX_BYTES
    {
        return None;
    }
    // The file can grow after the length check, so the read stops one byte past the bound.
    let mut text = String::new();
    file.take(MAX_BYTES + 1).read_to_string(&mut text).ok()?;
    if text.len() as u64 > MAX_BYTES {
        return None;
    }
    Some(py_strip(&text).to_owned())
}

/// Without unix ownership and mode bits the credential cannot be trusted, so break-glass
/// never admits.
#[cfg(not(unix))]
fn read_credential(_path: &Path) -> Option<String> {
    None
}

/// Whether the request carries any of the four session selector headers, an empty value
/// included.
pub fn presents_session_selector(headers: &HeaderMap) -> bool {
    SESSION_SELECTOR_HEADERS
        .iter()
        .any(|name| headers.contains_key(*name))
}

/// Whether the bearer token, split as Python's `authorization.split(maxsplit=1)` splits
/// it, is exactly the machine key: the `api_key` of the bootstrap file at `bootstrap`,
/// read again for every request, as Python's `read_local_api_token` reads it fresh. A file
/// that cannot be read or parsed, or that holds no key, matches no bearer. The file is
/// parsed with gcore's bootstrap parser, which validates the whole mapping where Python
/// reads only `api_key`, so a file gcore refuses fails closed here.
pub async fn presents_machine_bearer(bootstrap: &Path, headers: &HeaderMap) -> bool {
    let Some(Some(token)) = bearer_token(headers) else {
        return false;
    };
    let Some(machine_key) = read_machine_key(bootstrap).await else {
        return false;
    };
    constant_time_eq(token.as_bytes(), machine_key.as_bytes())
}

/// The stripped, nonempty `api_key` of the bootstrap file, or `None` on any failure.
async fn read_machine_key(bootstrap: &Path) -> Option<String> {
    let contents = tokio::time::timeout(
        MACHINE_KEY_READ_TIMEOUT,
        tokio::fs::read_to_string(bootstrap),
    )
    .await
    .ok()?
    .ok()?;
    parse_hub_database_bootstrap(&contents).ok()??.api_key
}

/// The refusal for a session selector beside a credential that names no session.
pub(super) fn session_requires_bound_credential() -> Refusal {
    Refusal {
        status: StatusCode::FORBIDDEN,
        code: Some(SESSION_REQUIRES_BOUND_CREDENTIAL),
        message: Cow::Borrowed(SESSION_REQUIRES_BOUND_CREDENTIAL_MESSAGE),
    }
}
