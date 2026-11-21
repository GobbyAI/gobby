//! The hub identity steps a start runs before it serves: the `_personal` project, the sole
//! installed user, this machine's row and its system session.
//!
//! Each function takes a `postgres::GenericClient`, so the CLI and the daemon's blocking hub step
//! share them. All SQL is parameterized.

use postgres::GenericClient;
use uuid::Uuid;

use crate::bootstrap::FilesHomeView;

/// Why an identity step failed.
#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    /// The hub holds `n` users where exactly one is required.
    #[error("Expected exactly one installed user, found {0}; run gobby install to repair identity")]
    NoSoleUser(i64),
    /// Any other failure; the text is shown unchanged.
    #[error("{0}")]
    Other(String),
}

/// The deterministic system-session id for one machine.
pub fn system_session_id(_machine_id: Uuid) -> Uuid {
    Uuid::nil()
}

/// The machine-scoped external id of a system session.
pub fn system_session_external_id(_machine_id: Uuid) -> String {
    String::new()
}

/// Python's `platform.system()` name for a Rust `std::env::consts::OS` value.
pub fn python_platform_system(_os_name: &str) -> String {
    String::new()
}

/// This host's name, as Python's `socket.gethostname()` reports it.
pub fn local_hostname() -> Option<String> {
    None
}

/// The lowest non-negative node ref absent from `taken`; released refs are reused.
pub fn lowest_free_ref(_taken: &[i32]) -> i32 {
    0
}

/// Upserts the `_personal` project and, in local mode with a files_home, its marker file.
pub fn ensure_personal_project(
    _client: &mut impl GenericClient,
    _view: &FilesHomeView,
) -> Result<(), IdentityError> {
    Ok(())
}

/// The id of the hub's one installed user.
pub fn require_sole_user(_client: &mut impl GenericClient) -> Result<Uuid, IdentityError> {
    Err(IdentityError::Other("unimplemented".into()))
}

/// Registers this machine for `owner_user_id`, or refreshes it in place; returns its id.
pub fn upsert_machine_seen(
    _client: &mut impl GenericClient,
    machine_id: Uuid,
    _owner_user_id: Uuid,
) -> Result<Uuid, IdentityError> {
    Ok(machine_id)
}

/// Creates this machine's system session once and leaves an existing one in place.
pub fn ensure_system_session(
    _client: &mut impl GenericClient,
    _machine_id: Uuid,
) -> Result<(), IdentityError> {
    Ok(())
}

#[cfg(test)]
mod tests;
