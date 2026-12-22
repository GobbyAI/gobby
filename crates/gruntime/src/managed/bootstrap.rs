//! The managed runtime files of Python's `ManagedCredentialManager`
//! (src/gobby/storage/managed_credentials.py): the private runtime directories
//! (`_ensure_private_directory`, :930-934), `bootstrap.json` (`_materialize_bootstrap`,
//! :855-896, and `_delete_bootstrap`, :936-951) and `revocation-retry.json`
//! (`_delete_retry_record` and `_write_retry_record`, :953-981).
//!
//! The JSON is written as Python's `json.dump(payload, separators=(",", ":"), sort_keys=True)`
//! writes it, `ensure_ascii` included, so the bytes are equal. Errors carry no path content or
//! payload: the bootstrap names the scoped DSN, which holds the role password.

#[cfg(any(unix, test))]
use std::fmt::Write as _;
use std::fs;
#[cfg(unix)]
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io;
#[cfg(unix)]
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
#[cfg(any(unix, test))]
use std::time::UNIX_EPOCH;

use serde_json::Value;
use uuid::Uuid;

use super::credential::CredentialError;

const BOOTSTRAP_FILE: &str = "bootstrap.json";
const RETRY_FILE: &str = "revocation-retry.json";
const UNSUPPORTED: &str = "private managed credential files are unsupported on this platform";

pub(super) fn require_private_files() -> Result<(), CredentialError> {
    if cfg!(unix) {
        Ok(())
    } else {
        Err(CredentialError::InvalidRequest(UNSUPPORTED))
    }
}

/// The fields `_materialize_bootstrap` writes to `<runtime_root>/<execution>/bootstrap.json`.
/// `scoped_dsn` holds the role password, so the type has no `Debug`.
#[derive(Clone, Copy)]
pub struct Bootstrap<'a> {
    pub managed_execution_id: Uuid,
    pub role_name: &'a str,
    pub credential_generation: i32,
    pub expires_at: SystemTime,
    pub scoped_dsn: &'a str,
}

/// `_materialize_bootstrap`: the private runtime directories and the atomically replaced
/// `bootstrap.json`. Returns the bootstrap path.
///
/// Python's order: both directories are made 0700; the payload is written to an exclusive
/// `.bootstrap-*.json` temp file in the execution directory (created 0600 with `O_CREAT |
/// O_EXCL`, which refuses a symlink there as mkstemp's `O_NOFOLLOW` does), set 0600, synced, and
/// renamed over `bootstrap.json`; any failure before the rename removes the temp file. The
/// native directory sync after the rename is an addition (rulings R4 item 4, R18): the renamed
/// file is already visible, so a failed sync is logged and the write counts as done.
#[cfg(unix)]
pub fn materialize_bootstrap(
    runtime_root: &Path,
    bootstrap: &Bootstrap<'_>,
) -> Result<PathBuf, CredentialError> {
    let execution_root = execution_root(runtime_root, bootstrap.managed_execution_id);
    ensure_private_directory(runtime_root, &execution_root).map_err(|_| issuance())?;
    let bootstrap_path = execution_root.join(BOOTSTRAP_FILE);
    let mut payload = String::from("{\"credential_generation\":");
    let _ = write!(payload, "{}", bootstrap.credential_generation);
    payload.push_str(",\"database_url\":");
    payload.push_str(&json_string(bootstrap.scoped_dsn));
    payload.push_str(",\"expires_at\":");
    payload.push_str(&json_string(
        &isoformat(bootstrap.expires_at).ok_or_else(issuance)?,
    ));
    payload.push_str(",\"managed_execution_id\":");
    payload.push_str(&json_string(&bootstrap.managed_execution_id.to_string()));
    payload.push_str(",\"role_name\":");
    payload.push_str(&json_string(bootstrap.role_name));
    payload.push('}');

    replace_private_file(&bootstrap_path, ".bootstrap-", payload.as_bytes())
        .map_err(|_| issuance())?;
    if let Err(error) = File::open(&execution_root).and_then(|directory| directory.sync_all()) {
        tracing::warn!(
            target: "gobby.runtime",
            "managed bootstrap directory sync failed after the rename: {}",
            error.kind()
        );
    }
    Ok(bootstrap_path)
}

#[cfg(not(unix))]
pub fn materialize_bootstrap(
    _runtime_root: &Path,
    _bootstrap: &Bootstrap<'_>,
) -> Result<PathBuf, CredentialError> {
    Err(CredentialError::InvalidRequest(UNSUPPORTED))
}

/// `_delete_bootstrap`: with no generation the file is removed; otherwise only a bootstrap
/// naming that generation is, and an unreadable or non-JSON one is removed too. As in Python, a
/// bootstrap that is not UTF-8 text or not a JSON object refuses (Python's `UnicodeDecodeError`
/// and `AttributeError` escape its handler).
pub(super) fn delete_bootstrap(
    runtime_root: &Path,
    managed_execution_id: Uuid,
    generation: Option<i32>,
) -> io::Result<()> {
    let bootstrap_path = execution_root(runtime_root, managed_execution_id).join(BOOTSTRAP_FILE);
    let Some(generation) = generation else {
        return remove_missing_ok(&bootstrap_path);
    };
    let Ok(bytes) = fs::read(&bootstrap_path) else {
        return remove_missing_ok(&bootstrap_path);
    };
    let text = String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bootstrap is not UTF-8"))?;
    let Ok(payload) = serde_json::from_str::<Value>(&text) else {
        return remove_missing_ok(&bootstrap_path);
    };
    let Value::Object(payload) = payload else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bootstrap is not a JSON object",
        ));
    };
    if payload
        .get("credential_generation")
        .is_some_and(|value| python_equals_int(value, generation))
    {
        remove_missing_ok(&bootstrap_path)?;
    }
    Ok(())
}

/// `_write_retry_record`: `revocation-retry.json` in the private execution directory, opened
/// `O_WRONLY | O_CREAT | O_TRUNC` at 0600, synced, then set 0600.
#[cfg(unix)]
pub(super) fn write_retry_record(
    runtime_root: &Path,
    managed_execution_id: Uuid,
    generation: Option<i32>,
    reason: &str,
    failure_code: &str,
) -> io::Result<()> {
    let execution_root = execution_root(runtime_root, managed_execution_id);
    ensure_private_directory(runtime_root, &execution_root)?;
    let retry_path = execution_root.join(RETRY_FILE);
    let recorded_at = isoformat(SystemTime::now())
        .ok_or_else(|| io::Error::other("the clock is before the epoch"))?;
    let mut payload = String::from("{\"credential_generation\":");
    match generation {
        Some(generation) => {
            let _ = write!(payload, "{generation}");
        }
        None => payload.push_str("null"),
    }
    payload.push_str(",\"failure_code\":");
    payload.push_str(&json_string(failure_code));
    payload.push_str(",\"managed_execution_id\":");
    payload.push_str(&json_string(&managed_execution_id.to_string()));
    payload.push_str(",\"reason\":");
    payload.push_str(&json_string(reason));
    payload.push_str(",\"recorded_at\":");
    payload.push_str(&json_string(&recorded_at));
    payload.push('}');
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&retry_path)?;
    file.write_all(payload.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::set_permissions(&retry_path, Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
pub(super) fn write_retry_record(
    _runtime_root: &Path,
    _managed_execution_id: Uuid,
    _generation: Option<i32>,
    _reason: &str,
    _failure_code: &str,
) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// `_delete_retry_record`.
pub(super) fn delete_retry_record(
    runtime_root: &Path,
    managed_execution_id: Uuid,
) -> io::Result<()> {
    remove_missing_ok(&execution_root(runtime_root, managed_execution_id).join(RETRY_FILE))
}

/// `_execution_root`: `<runtime_root>/<execution>`.
pub(super) fn execution_root(runtime_root: &Path, managed_execution_id: Uuid) -> PathBuf {
    runtime_root.join(managed_execution_id.to_string())
}

/// `_ensure_private_directory`: the runtime root (with its parents) and the execution
/// directory, each made with mode 0700 when absent and then set to 0700.
#[cfg(unix)]
fn ensure_private_directory(runtime_root: &Path, execution_root: &Path) -> io::Result<()> {
    private_directory(runtime_root, true)?;
    private_directory(execution_root, false)
}

/// `Path.mkdir(mode=0o700, parents=parents, exist_ok=True)` then `os.chmod(path, 0o700)`. As in
/// pathlib, missing parents are made with the default mode, and an existing directory (a symlink
/// to one included) is accepted.
#[cfg(unix)]
fn private_directory(directory: &Path, parents: bool) -> io::Result<()> {
    make_directory(directory, parents)?;
    fs::set_permissions(directory, Permissions::from_mode(0o700))
}

/// `Path.mkdir(mode=0o700, parents=parents, exist_ok=True)` alone: the mode applies (under the
/// umask) only to a directory this call makes, and an existing one keeps its mode.
#[cfg(unix)]
pub(super) fn make_directory(directory: &Path, parents: bool) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    let made = match builder.create(directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound && parents => {
            match directory.parent() {
                Some(parent) => fs::create_dir_all(parent)?,
                None => return Err(error),
            }
            builder.create(directory)
        }
        made => made,
    };
    if let Err(error) = made
        && !directory.is_dir()
    {
        return Err(error);
    }
    Ok(())
}

/// The atomic private replace both Python writers spell out: `tempfile.mkstemp(prefix=prefix,
/// suffix=".json", dir=<target's directory>)` (created 0600 with `O_CREAT | O_EXCL`, which
/// refuses a symlink there as mkstemp's `O_NOFOLLOW` does), `fchmod(0o600)`, the bytes, `fsync`,
/// close and `os.replace` over `target`; any failure before the rename removes the temp file.
/// No directory sync: a caller that adds one does so after this returns.
#[cfg(unix)]
pub(super) fn replace_private_file(target: &Path, prefix: &str, bytes: &[u8]) -> io::Result<()> {
    let directory = target
        .parent()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let temporary = directory.join(format!("{prefix}{}.json", Uuid::new_v4().simple()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let replaced = write_synced(file, bytes).and_then(|()| fs::rename(&temporary, target));
    if replaced.is_err() {
        let _ = remove_missing_ok(&temporary);
    }
    replaced
}

/// `fchmod(0o600)`, the bytes, `fsync`, and close.
#[cfg(not(unix))]
pub(super) fn replace_private_file(_target: &Path, _prefix: &str, _bytes: &[u8]) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(unix)]
fn write_synced(mut file: File, bytes: &[u8]) -> io::Result<()> {
    file.set_permissions(Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// `Path.unlink(missing_ok=True)`.
fn remove_missing_ok(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// Python's `==` between a decoded JSON value and an `int`: numbers compare by value and
/// `True`/`False` equal 1/0.
pub(super) fn python_equals_int(value: &Value, expected: i32) -> bool {
    match value {
        Value::Number(number) => {
            number.as_i64() == Some(i64::from(expected))
                || (!number.is_i64()
                    && !number.is_u64()
                    && number.as_f64() == Some(f64::from(expected)))
        }
        Value::Bool(flag) => i32::from(*flag) == expected,
        _ => false,
    }
}

/// A JSON string as Python's `json.dumps` writes it with `ensure_ascii=True`: `"` and `\` and
/// the five short control escapes, and every other character outside space to `~` as lowercase
/// `\uXXXX` UTF-16 units.
#[cfg(any(unix, test))]
fn json_string(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len() + 2);
    encoded.push('"');
    for character in text.chars() {
        match character {
            '"' => encoded.push_str("\\\""),
            '\\' => encoded.push_str("\\\\"),
            '\n' => encoded.push_str("\\n"),
            '\r' => encoded.push_str("\\r"),
            '\t' => encoded.push_str("\\t"),
            '\u{8}' => encoded.push_str("\\b"),
            '\u{c}' => encoded.push_str("\\f"),
            ' '..='~' => encoded.push(character),
            _ => {
                let mut units = [0_u16; 2];
                for unit in character.encode_utf16(&mut units) {
                    let _ = write!(encoded, "\\u{unit:04x}");
                }
            }
        }
    }
    encoded.push('"');
    encoded
}

/// Python's `datetime.isoformat()` for a UTC datetime: `YYYY-MM-DDTHH:MM:SS+00:00`, with a
/// six-digit fraction only when the microseconds are not zero. `None` before the epoch.
#[cfg(any(unix, test))]
pub(super) fn isoformat(at: SystemTime) -> Option<String> {
    let since = at.duration_since(UNIX_EPOCH).ok()?;
    let seconds = since.as_secs();
    let days = i64::try_from(seconds / 86_400).ok()?;
    let of_day = seconds % 86_400;
    // H. Hinnant's `civil_from_days`.
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    let mut text = format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        of_day / 3_600,
        of_day % 3_600 / 60,
        of_day % 60
    );
    let micros = since.subsec_micros();
    if micros != 0 {
        let _ = write!(text, ".{micros:06}");
    }
    text.push_str("+00:00");
    Some(text)
}

#[cfg(unix)]
fn issuance() -> CredentialError {
    CredentialError::Issuance
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::{isoformat, json_string};

    #[test]
    fn isoformat_matches_python() {
        // datetime.fromtimestamp(t, UTC).isoformat()
        for (seconds, micros, expected) in [
            (0, 0, "1970-01-01T00:00:00+00:00"),
            (1_767_228_600, 0, "2026-01-01T00:50:00+00:00"),
            (951_782_400, 5, "2000-02-29T00:00:00.000005+00:00"),
            (4_102_444_799, 999_999, "2099-12-31T23:59:59.999999+00:00"),
        ] {
            let at = UNIX_EPOCH + Duration::from_secs(seconds) + Duration::from_micros(micros);
            assert_eq!(isoformat(at).as_deref(), Some(expected));
        }
    }

    #[test]
    fn json_string_matches_python_ensure_ascii() {
        // json.dumps(text)
        for (text, expected) in [
            ("plain", "\"plain\""),
            ("q\"b\\", "\"q\\\"b\\\\\""),
            (
                "\n\r\t\u{8}\u{c}\u{1}\u{7f}",
                "\"\\n\\r\\t\\b\\f\\u0001\\u007f\"",
            ),
            ("\u{e9}\u{1f600}", "\"\\u00e9\\ud83d\\ude00\""),
            ("a/b", "\"a/b\""),
        ] {
            assert_eq!(json_string(text), expected);
        }
    }
}
