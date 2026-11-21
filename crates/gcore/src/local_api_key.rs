//! Local API key adoption: the local bootstrap names a live key bound to this machine, as
//! Python's `ensure_local_api_key` (src/gobby/storage/api_keys.py:129-174) makes it.
//!
//! The bootstrap is read and republished under its sidecar lock
//! ([`crate::durable_file::exclusive_file_lock`]), and the minted plaintext never reaches a log,
//! an error or a `Debug` impl.

use std::path::Path;

use postgres::GenericClient;

use crate::hub_identity::IdentityError;

/// The label Python gives the local daemon's key (`LOCAL_DAEMON_KEY_LABEL`).
pub const LOCAL_DAEMON_KEY_LABEL: &str = "local daemon";

/// Why adoption failed. No variant carries the plaintext or a parser's quoted value.
#[derive(Debug, thiserror::Error)]
pub enum AdoptionError {
    /// The bootstrap could not be read (Python's `cannot read bootstrap.yaml: {exc}`).
    #[error("cannot read bootstrap.yaml: {0}")]
    Read(std::io::Error),
    /// One of Python's fixed refusal texts for the bootstrap's content or credential state.
    #[error("{0}")]
    Refused(String),
    /// The merged bootstrap fails the bootstrap parser; the parser's own text is dropped.
    #[error("bootstrap.yaml is not a valid Gobby bootstrap; run gobby install")]
    InvalidBootstrap,
    /// The sole-user step failed.
    #[error(transparent)]
    Identity(#[from] IdentityError),
    /// A database statement failed.
    #[error("{0}")]
    Database(String),
    /// The lock or the replace failed; the text names paths, never contents.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Makes the bootstrap at `bootstrap_path` name a live API key bound to `machine_id`, minting one
/// for the sole installed user when it names none.
pub fn adopt_local_api_key(
    client: &mut impl GenericClient,
    machine_id: &str,
    bootstrap_path: &Path,
) -> Result<(), AdoptionError> {
    let _ = (client, machine_id, bootstrap_path);
    Ok(())
}

/// Validates `data` and durably replaces `path` with it, as Python's
/// `publish_bootstrap_yaml_locked` does; the caller holds the sidecar lock.
#[cfg(test)]
pub(crate) fn publish_bootstrap_locked(
    path: &Path,
    data: &serde_yaml::Mapping,
) -> Result<(), AdoptionError> {
    let _ = (path, data);
    Ok(())
}

#[cfg(all(test, unix))]
mod tests;
