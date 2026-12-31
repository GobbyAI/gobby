//! Generation-store policy and dormant storage operations for binary promotion.

use std::fs::OpenOptions;
use std::io::{self, Read};
use std::path::Path;
use std::time::SystemTime;

use serde_json::{Map, Value};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::constant_time_eq;
use crate::version_pins::MANAGED_BIN_VERSION_PINS;

mod state;
mod store;

pub use state::{
    burn_version, clear_hold, extend_hold, extend_pin, find_generation, hold_status, list_pins,
    pin_generation, set_hold, unpin_generation,
};
pub use store::{GenerationLock, installed_digest, retain_outgoing, retention_refusal};

/// One retained generation as its manifest records it, for `gobby rollback list` and `burn`.
#[derive(Debug, Clone, PartialEq)]
pub struct RetainedGeneration {
    /// The generation's directory name.
    pub id: String,
    pub seq: u64,
    /// The manifest's `created_at`, or null when it has none.
    pub created_at: Value,
    /// The manifest's member records by binary name, in manifest order.
    pub members: Map<String, Value>,
}

/// The retained generations, oldest first, read with the store's link-skipping,
/// no-follow scan. A store that does not exist has none.
pub fn list_generations(bin_dir: &Path) -> io::Result<Vec<RetainedGeneration>> {
    Ok(store::list_generations(&bin_dir.join(store::STORE))?
        .into_iter()
        .map(|generation| RetainedGeneration {
            id: generation.id,
            seq: generation.seq,
            created_at: generation.created_at,
            members: generation.members,
        })
        .collect())
}

#[cfg(test)]
mod tests;

/// Explain why a managed binary cannot be promoted, without locking or writing.
///
/// The promotion caller checks this before hashing or replacing any files. The
/// final check belongs under the generation lock when that path is wired.
pub fn promotion_refusal(
    bin_dir: &Path,
    name: &str,
    version: Option<&str>,
    hold_token: Option<&str>,
    now: SystemTime,
) -> Option<String> {
    if !MANAGED_BIN_VERSION_PINS.iter().any(|pin| pin.name == name) {
        return None;
    }
    let path = bin_dir.join("generations").join("state.json");
    match refusal_reason(&path, name, version, hold_token, now) {
        Ok(None) => None,
        Ok(Some(reason)) | Err(reason) => Some(format!("promotion refused: {reason}")),
    }
}

fn refusal_reason(
    path: &Path,
    name: &str,
    version: Option<&str>,
    token: Option<&str>,
    now: SystemTime,
) -> Result<Option<String>, String> {
    let Some(state) = read_state(path, false)? else {
        return Ok(None);
    };
    let burned = match section(&state, "burned")? {
        Some(binaries) => section(binaries, name)?,
        None => None,
    };
    if let (Some(version), Some(burned)) = (version, burned)
        && burned.contains_key(version)
    {
        return Ok(Some(format!(
            "{name} {version} is burned; a burned version is never promoted again, so bump the patch version"
        )));
    }

    let Some(hold) = state.get("hold").filter(|hold| !hold.is_null()) else {
        return Ok(None);
    };
    let hold = hold.as_object().ok_or("generation hold is not an object")?;
    let field = |name: &str| hold.get(name).and_then(Value::as_str);
    if field("expires_at")
        .and_then(parse_expiry)
        .is_some_and(|expiry| expiry <= OffsetDateTime::from(now))
    {
        return Ok(None);
    }
    if let (Some(token), Some(stored)) = (token, field("token"))
        && constant_time_eq(stored.as_bytes(), token.as_bytes())
    {
        return Ok(None);
    }
    let display = |name: &str| {
        let value = field(name).unwrap_or("None");
        let mut line = String::with_capacity(value.len());
        for character in value.chars() {
            if character.is_control() {
                line.extend(character.escape_debug());
            } else {
                line.push(character);
            }
        }
        line
    };
    Ok(Some(format!(
        "the generation store is held by task {} in session {} until {}; pass its hold token",
        display("task_id"),
        display("session_id"),
        display("expires_at"),
    )))
}

fn section<'a>(
    parent: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a Map<String, Value>>, String> {
    parent
        .get(key)
        .map(|value| {
            value
                .as_object()
                .ok_or_else(|| format!("generation state {key} is not an object"))
        })
        .transpose()
}

fn read_state(path: &Path, no_follow: bool) -> Result<Option<Map<String, Value>>, String> {
    let unreadable = |error| {
        format!(
            "generation state is unreadable: {}: {error}",
            path.display()
        )
    };
    let metadata = if no_follow {
        path.symlink_metadata()
    } else {
        path.metadata()
    };
    match metadata {
        Ok(metadata) if metadata.is_file() && !(no_follow && store::is_link(&metadata)) => {}
        Ok(_) => return Err(unreadable(io::ErrorKind::InvalidInput.into())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(unreadable(error)),
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Avoid blocking if a FIFO replaced the observed entry before open.
        options.custom_flags(libc::O_NONBLOCK);
    }
    if no_follow {
        store::no_follow(&mut options);
    }
    let mut file = options.open(path).map_err(unreadable)?;
    let metadata = file.metadata().map_err(unreadable)?;
    if !metadata.is_file() || (no_follow && store::is_link(&metadata)) {
        return Err(unreadable(io::ErrorKind::InvalidInput.into()));
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(unreadable)?;
    let value = serde_json::from_str(&text)
        .map_err(|error| format!("generation state is not JSON: {}: {error}", path.display()))?;
    match value {
        Value::Object(state) => Ok(Some(state)),
        _ => Err(format!(
            "generation state is not an object: {}",
            path.display()
        )),
    }
}

fn parse_expiry(value: &str) -> Option<OffsetDateTime> {
    // The Python writer emits ISO timestamps. Accept its canonical form and
    // naive dates/times as UTC, but keep other unrecognized holds active.
    // RFC 3339 can also parse leap seconds, which Python's parser rejects.
    if value.get(17..19) == Some("60") || value.ends_with('z') {
        return None;
    }
    let date = value.get(..10)?;
    let timestamp = if value.len() == 10 {
        format!("{date}T00:00:00Z")
    } else {
        let time = value.get(11..)?;
        let suffix = value.get(19..)?;
        let zone = if suffix.ends_with('Z') || suffix.contains(['+', '-']) {
            ""
        } else {
            "Z"
        };
        format!("{date}T{time}{zone}")
    };
    let parsed = OffsetDateTime::parse(&timestamp, &Rfc3339).ok()?;
    (parsed.year() > 0 && parsed.offset().whole_seconds().unsigned_abs() < 86_400).then_some(parsed)
}
