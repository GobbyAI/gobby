//! Local API key adoption: the local bootstrap names a live key bound to this machine, as
//! Python's `ensure_local_api_key` (src/gobby/storage/api_keys.py:129-174) makes it.
//!
//! The bootstrap is read and republished under its sidecar lock
//! ([`crate::durable_file::exclusive_file_lock`]), and the minted plaintext never reaches a log,
//! an error or a `Debug` impl.

use std::path::{Path, PathBuf};

use postgres::GenericClient;
use serde_yaml::{Mapping, Value};
use uuid::Uuid;

use crate::api_key_format;
use crate::bootstrap::{parse_files_home_view, parse_hub_database_bootstrap};
use crate::durable_file::{FileLock, durable_replace, exclusive_file_lock};
use crate::hub_identity::{IdentityError, require_sole_user};

/// The label Python gives the local daemon's key (`LOCAL_DAEMON_KEY_LABEL`).
pub const LOCAL_DAEMON_KEY_LABEL: &str = "local daemon";

const BOOTSTRAP_FILENAME: &str = "bootstrap.yaml";
const ROTATION_KEY: &str = "credential_rotation";
const CREDENTIAL_STATE_CHANGED: &str = "credential state changed; reread bootstrap before \
     writing; run `gobby datastores rotate-password postgres` to resume pending rotation";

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
    /// A database statement failed. The text is fixed and the driver error stays typed as the
    /// source, so the caller renders its class and never the server's text.
    #[error("PostgreSQL key statement failed")]
    Database(#[from] postgres::Error),
    /// The lock or the replace failed; the text names paths, never contents.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The publish failed and so did the readback that would show whether the file names the
    /// minted key, so the key stays live. The `Display` is the publish error's; the caller warns
    /// the readback failure.
    #[error("{error}")]
    ReadbackFailed {
        readback: ReadbackFailure,
        error: Box<AdoptionError>,
    },
}

impl AdoptionError {
    /// The failed readback after a failed publish, which the caller warns before this error.
    pub fn readback_failure(&self) -> Option<&ReadbackFailure> {
        match self {
            Self::ReadbackFailed { readback, .. } => Some(readback),
            _ => None,
        }
    }
}

/// A minted key left live because the bootstrap readback after its failed publish failed. Its
/// `Display` is Python's warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadbackFailure {
    key_id: Uuid,
}

impl std::fmt::Display for ReadbackFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Bootstrap readback failed after publishing API key {}; leaving it live",
            self.key_id
        )
    }
}

/// A minted key's plaintext. It goes only into the serialized bootstrap and its hash.
struct LocalApiKey(String);

impl std::fmt::Debug for LocalApiKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("<redacted>")
    }
}

/// What adoption did when it did not fail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptionOutcome {
    /// The bootstrap names a live key bound to this machine, or it is not in local mode.
    Settled,
    /// The bootstrap is a legacy config, so nothing was read or written. The caller warns.
    LegacySkipped(LegacySkip),
}

/// A legacy config that adoption skipped. Its `Display` is Python's warning, with the hint to
/// migrate to the canonical bootstrap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacySkip {
    legacy: PathBuf,
    canonical: String,
}

impl std::fmt::Display for LegacySkip {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Skipping local API key adoption: {} is a legacy config with no sibling \
             bootstrap.yaml; run `gobby install` to migrate to {}",
            self.legacy.display(),
            self.canonical
        )
    }
}

/// Makes the bootstrap at `bootstrap_path` name a live API key bound to `machine_id`, minting one
/// for the sole installed user when it names none. A legacy config is skipped and returned as
/// [`AdoptionOutcome::LegacySkipped`], and a failed readback after a failed publish is
/// [`AdoptionError::ReadbackFailed`]; adoption logs nothing.
pub fn adopt_local_api_key(
    client: &mut impl GenericClient,
    machine_id: &str,
    bootstrap_path: &Path,
) -> Result<AdoptionOutcome, AdoptionError> {
    if bootstrap_path.file_name() != Some(BOOTSTRAP_FILENAME.as_ref()) {
        let canonical = crate::bootstrap::bootstrap_path().map_or_else(
            || BOOTSTRAP_FILENAME.to_owned(),
            |path| path.display().to_string(),
        );
        return Ok(AdoptionOutcome::LegacySkipped(LegacySkip {
            legacy: bootstrap_path.to_path_buf(),
            canonical,
        }));
    }
    adopt_bootstrap(client, machine_id, bootstrap_path).map(|()| AdoptionOutcome::Settled)
}

/// Adoption on the canonical `bootstrap.yaml` at `bootstrap_path`.
fn adopt_bootstrap(
    client: &mut impl GenericClient,
    machine_id: &str,
    bootstrap_path: &Path,
) -> Result<(), AdoptionError> {
    let _lock = exclusive_file_lock(bootstrap_path)?;
    let mut data = read_bootstrap(bootstrap_path)?;
    if !is_local(&data) {
        return Ok(());
    }
    let machine = parse_uuid(machine_id)
        .ok_or_else(|| AdoptionError::Refused("badly formed hexadecimal UUID string".into()))?;
    if let (Some(key), Some(key_id)) = (string_at(&data, "api_key"), string_at(&data, "api_key_id"))
        && is_live_for_machine(client, key_id, key, machine)?
    {
        return Ok(());
    }
    let user = require_sole_user(client)?;
    let plaintext = LocalApiKey(api_key_format::generate());
    let minted: Uuid = client
        .query_one(
            "INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label) \
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
            &[
                &Uuid::new_v4(),
                &user,
                &machine,
                &api_key_format::hash(&plaintext.0),
                &api_key_format::hint(&plaintext.0),
                &LOCAL_DAEMON_KEY_LABEL,
            ],
        )?
        .get(0);
    let minted_id = minted.to_string();
    data.insert(text("api_key"), Value::String(plaintext.0));
    data.insert(text("api_key_id"), text(&minted_id));
    let Err(error) = publish_bootstrap_locked(bootstrap_path, &data) else {
        return Ok(());
    };
    // The rename is the commit point: a key the file may name stays live, and one it provably
    // does not name is revoked (api_keys.py:160-173).
    let Ok(readback) = read_bootstrap(bootstrap_path) else {
        return Err(AdoptionError::ReadbackFailed {
            readback: ReadbackFailure { key_id: minted },
            error: Box::new(error),
        });
    };
    if string_at(&readback, "api_key_id") != Some(minted_id.as_str()) {
        client.query_opt(
            "UPDATE api_keys SET revoked_at = COALESCE(revoked_at, now()) \
             WHERE id = $1 AND user_id = $2 RETURNING id",
            &[&minted, &user],
        )?;
    }
    Err(error)
}

/// Python's `is_live_for_machine`: an id that is not a UUID is never live.
fn is_live_for_machine(
    client: &mut impl GenericClient,
    key_id: &str,
    key: &str,
    machine: Uuid,
) -> Result<bool, AdoptionError> {
    let Some(key_id) = parse_uuid(key_id) else {
        return Ok(false);
    };
    let row = client.query_opt(
        "SELECT 1 FROM api_keys \
         WHERE id = $1 AND key_hash = $2 AND machine_id = $3 AND revoked_at IS NULL",
        &[&key_id, &api_key_format::hash(key), &machine],
    )?;
    Ok(row.is_some())
}

/// Publishes `data` when the file still holds the credentials of `expected`, and refuses a
/// missing or irregular file. Reading, comparing and replacing happen under `lock`, which must
/// be the [`exclusive_file_lock`] of this same `path`: another one is refused before the file is
/// read. A refusal leaves the file as it is, and no error quotes a value of it.
pub fn publish_bootstrap_expecting(
    lock: &FileLock,
    path: &Path,
    data: &Mapping,
    expected: &Mapping,
) -> Result<(), AdoptionError> {
    let refused = |message: &str| Err(AdoptionError::Refused(message.to_owned()));
    if !lock.guards(path) {
        return refused("the lock is not the lock of this bootstrap.yaml");
    }
    let existing = read_regular_bootstrap(path)?;
    if existing.is_empty() || credential_state(&existing) != credential_state(expected) {
        return refused(CREDENTIAL_STATE_CHANGED);
    }
    replace_bootstrap(path, &existing, data)
}

/// Reads the bootstrap file for a caller that will replace it, and a missing one as an empty
/// mapping. A link is refused, because the replacement would leave its target behind.
pub fn read_regular_bootstrap(path: &Path) -> Result<Mapping, AdoptionError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => read_bootstrap(path),
        Ok(_) => Err(AdoptionError::Refused(
            "bootstrap.yaml must be a regular file".to_owned(),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Mapping::new()),
        Err(error) => Err(AdoptionError::Read(error)),
    }
}

/// Reads and merges the current bootstrap under its lock, allowing a missing file.
pub fn update_bootstrap_locked(
    lock: &FileLock,
    path: &Path,
    merge: impl FnOnce(&Mapping) -> Result<Mapping, AdoptionError>,
    before_publish: impl FnOnce() -> Result<(), AdoptionError>,
) -> Result<Mapping, AdoptionError> {
    if !lock.guards(path) {
        return Err(AdoptionError::Refused(
            "the lock is not the lock of this bootstrap.yaml".to_owned(),
        ));
    }
    let existing = read_regular_bootstrap(path)?;
    let data = merge(&existing)?;
    replace_bootstrap_checked(path, &existing, &data, before_publish)
}

/// Applies the publisher's validation without writing the bootstrap.
pub fn validate_bootstrap_update(existing: &Mapping, data: &Mapping) -> Result<(), AdoptionError> {
    validated_payload(existing, data).map(drop)
}

/// Validates `data` and durably replaces `path` with it, as Python's
/// `publish_bootstrap_yaml_locked` does; the caller holds the sidecar lock.
fn publish_bootstrap_locked(path: &Path, data: &Mapping) -> Result<(), AdoptionError> {
    let exists = path.exists();
    let existing = if exists {
        read_bootstrap(path)?
    } else {
        Mapping::new()
    };
    // Adoption passes no expected credentials, so the mapping is its own expectation.
    if exists && credential_state(&existing) != credential_state(data) {
        return Err(AdoptionError::Refused(CREDENTIAL_STATE_CHANGED.to_owned()));
    }
    replace_bootstrap(path, &existing, data)
}

fn replace_bootstrap(path: &Path, existing: &Mapping, data: &Mapping) -> Result<(), AdoptionError> {
    replace_bootstrap_checked(path, existing, data, || Ok(())).map(drop)
}

fn replace_bootstrap_checked(
    path: &Path,
    existing: &Mapping,
    data: &Mapping,
    before_publish: impl FnOnce() -> Result<(), AdoptionError>,
) -> Result<Mapping, AdoptionError> {
    let merged = validated_payload(existing, data)?;
    let payload = serde_yaml::to_string(&merged).map_err(|_| AdoptionError::InvalidBootstrap)?;
    before_publish()?;
    durable_replace(path, payload.as_bytes(), 0o600)?;
    Ok(merged)
}

/// Python's `validated_bootstrap_payload`: the owner-field merge, the pending-rotation check and
/// the bootstrap parsers, whose normalized `files_home` and `hub_daemon_url` are written back.
fn validated_payload(existing: &Mapping, data: &Mapping) -> Result<Mapping, AdoptionError> {
    let mut merged = merge_owner_fields(existing, data.clone());
    check_pending_rotation(&merged)?;
    let yaml = serde_yaml::to_string(&merged).map_err(|_| AdoptionError::InvalidBootstrap)?;
    // A parser error can quote the file's values, so only the fixed text is kept.
    if !matches!(parse_hub_database_bootstrap(&yaml), Ok(Some(_))) {
        return Err(AdoptionError::InvalidBootstrap);
    }
    let view = parse_files_home_view(&yaml).map_err(|_| AdoptionError::InvalidBootstrap)?;
    match view.files_home.as_deref().and_then(Path::to_str) {
        Some(files_home) => {
            merged.insert(text("files_home"), text(files_home));
        }
        None => {
            merged.shift_remove("files_home");
        }
    }
    match view.hub_daemon_url {
        Some(url) => {
            merged.insert(text("hub_daemon_url"), Value::String(url));
        }
        None => {
            merged.shift_remove("hub_daemon_url");
        }
    }
    Ok(merged)
}

/// Python's `_merge_owner_fields`: local mode keeps an existing `files_home` when the new one is
/// blank and drops `hub_daemon_url`; remote mode keeps an existing `hub_daemon_url` when the new
/// one is blank and drops `files_home` and `hub`.
fn merge_owner_fields(existing: &Mapping, mut merged: Mapping) -> Mapping {
    let mode = merged
        .get("datastore_mode")
        .or_else(|| existing.get("datastore_mode"));
    let (kept, dropped): (&str, &[&str]) = if mode.and_then(Value::as_str) == Some("remote") {
        ("hub_daemon_url", &["files_home", "hub"])
    } else {
        ("files_home", &["hub_daemon_url"])
    };
    if is_blank(merged.get(kept))
        && !is_blank(existing.get(kept))
        && let Some(value) = existing.get(kept)
    {
        merged.insert(text(kept), value.clone());
    }
    for key in dropped {
        merged.shift_remove(*key);
    }
    merged
}

/// Python's `pending_credential_rotation_from_mapping`; the passwords are never shown.
fn check_pending_rotation(data: &Mapping) -> Result<(), AdoptionError> {
    let Some(raw) = present(data, ROTATION_KEY) else {
        return Ok(());
    };
    let refuse = |message: String| Err(AdoptionError::Refused(message));
    if !is_local(data) {
        return refuse("pending credential rotation requires local datastore mode".into());
    }
    let Some(rotation) = raw.as_mapping() else {
        return refuse(format!("{ROTATION_KEY} must be a mapping"));
    };
    for key in ["role", "pending_password", "previous_password"] {
        if string_at(rotation, key).is_none_or(str::is_empty) {
            return refuse(format!("{ROTATION_KEY}.{key} must be a non-empty string"));
        }
    }
    Ok(())
}

/// Python's `read_bootstrap_yaml`: an absent file is an empty mapping; a present one must be
/// UTF-8 YAML holding a mapping. The read follows a symlink, as `Path.read_bytes` does.
fn read_bootstrap(path: &Path) -> Result<Mapping, AdoptionError> {
    if !path.exists() {
        return Ok(Mapping::new());
    }
    let refused = |message: &str| AdoptionError::Refused(message.to_owned());
    let raw = std::fs::read(path).map_err(AdoptionError::Read)?;
    let contents =
        String::from_utf8(raw).map_err(|_| refused("bootstrap.yaml is not valid UTF-8"))?;
    match serde_yaml::from_str::<Value>(&contents) {
        Ok(Value::Mapping(mapping)) => Ok(mapping),
        Ok(_) => Err(refused("bootstrap.yaml must contain a YAML mapping")),
        Err(_) => Err(refused("bootstrap.yaml is not valid YAML")),
    }
}

/// Python's `data.get("datastore_mode", "local") == "local"`; a null mode is not local.
pub fn is_local(data: &Mapping) -> bool {
    data.get("datastore_mode")
        .is_none_or(|mode| mode.as_str() == Some("local"))
}

/// Python's `(data.get("database_url"), data.get("credential_rotation"))`.
fn credential_state(data: &Mapping) -> (Option<&Value>, Option<&Value>) {
    (present(data, "database_url"), present(data, ROTATION_KEY))
}

/// The value at `key`, with a null read as absent, as Python's `dict.get` returns `None`.
fn present<'a>(data: &'a Mapping, key: &str) -> Option<&'a Value> {
    data.get(key).filter(|value| !value.is_null())
}

/// Python's `value in (None, "")`.
fn is_blank(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(value) => value.as_str() == Some(""),
    }
}

fn string_at<'a>(data: &'a Mapping, key: &str) -> Option<&'a str> {
    data.get(key).and_then(Value::as_str)
}

fn text(value: &str) -> Value {
    Value::String(value.to_owned())
}

/// Python's `uuid.UUID(value.strip())`.
fn parse_uuid(value: &str) -> Option<Uuid> {
    Uuid::parse_str(value.trim()).ok()
}

#[cfg(all(test, unix))]
mod tests;
