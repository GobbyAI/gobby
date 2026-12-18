//! Dormant generation-store state writes: the window hold, generation pins and burned versions.
//!
//! Each writer keeps GEN-ROLLBACK's on-disk state format (`bin_generations.py:205-391`), so a
//! hold, pin or burn written by either implementation is read and changed by the other. Every
//! write happens under the generation lock through the store's owner-only state writer.

use std::io;
use std::path::Path;
use std::time::SystemTime;

use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use super::section;
use super::store::{
    GenerationLock, STORE, installed_digest, installed_members, is_expired, list_generations,
    load_state, next_sequence, timestamp, write_state,
};
use crate::constant_time_eq;
use crate::random_token::token_urlsafe;
use crate::version_pins::MANAGED_BIN_VERSION_PINS;

#[cfg(test)]
mod tests;

/// Keep the generations a rollback needs until `expires_at`; returns the hold token.
///
/// The outgoing installed set is retained first, and the hold check, capture and hold record
/// all happen under one generation lock.
pub fn set_hold(
    bin_dir: &Path,
    task_id: &str,
    session_id: &str,
    expires_at: SystemTime,
    now: SystemTime,
) -> io::Result<String> {
    let moment = OffsetDateTime::from(now);
    let expires_at = OffsetDateTime::from(expires_at);
    check_expiry(expires_at, moment, "hold expiry")?;
    let token = token_urlsafe();
    locked(bin_dir, "set hold", |lock, store| {
        let state = load_state(store)?;
        if let Some(held) = state.get("hold").and_then(Value::as_object)
            && !is_expired(held.get("expires_at"), moment)
        {
            return Err(refusal(format!(
                "hold is already set by task {} until {}",
                python_str(held.get("task_id")),
                python_str(held.get("expires_at")),
            )));
        }
        let managed: Vec<&str> = MANAGED_BIN_VERSION_PINS
            .iter()
            .map(|pin| pin.name)
            .collect();
        lock.retain_outgoing(&managed, now)?;
        let mut state = load_state(store)?;
        let first_seq = first_held_sequence(&lock.bin_dir, &state, &managed)?;
        state.insert(
            "hold".into(),
            json!({
                "task_id": task_id,
                "session_id": session_id,
                "token": token,
                "set_at": timestamp(moment),
                "expires_at": timestamp(expires_at),
                "first_seq": first_seq,
            }),
        );
        write_state(store, state)
    })?;
    Ok(token)
}

/// Move the stored hold's expiry; only the holder's token may do so.
pub fn extend_hold(
    bin_dir: &Path,
    token: &str,
    expires_at: SystemTime,
    now: SystemTime,
) -> io::Result<()> {
    let expires_at = OffsetDateTime::from(expires_at);
    check_expiry(expires_at, OffsetDateTime::from(now), "hold expiry")?;
    locked(bin_dir, "extend hold", |_, store| {
        let mut state = load_state(store)?;
        let Some(hold) = state.get_mut("hold").and_then(Value::as_object_mut) else {
            return Err(refusal("no generation hold is set to extend"));
        };
        let matches = hold
            .get("token")
            .and_then(Value::as_str)
            .is_some_and(|stored| constant_time_eq(stored.as_bytes(), token.as_bytes()));
        if !matches {
            return Err(refusal("generation hold token does not match"));
        }
        hold.insert("expires_at".into(), timestamp(expires_at).into());
        write_state(store, state)
    })
}

/// Remove the stored hold; true when one was stored.
pub fn clear_hold(bin_dir: &Path) -> io::Result<bool> {
    if !bin_dir.join(STORE).exists() {
        return Ok(false);
    }
    locked(bin_dir, "clear hold", |_, store| {
        let mut state = load_state(store)?;
        if state.get("hold").is_none_or(Value::is_null) {
            return Ok(false);
        }
        state.insert("hold".into(), Value::Null);
        write_state(store, state)?;
        Ok(true)
    })
}

/// The stored hold without its token, or `None` when none is stored.
pub fn hold_status(bin_dir: &Path, now: SystemTime) -> io::Result<Option<Value>> {
    let state = load_state(&bin_dir.join(STORE))?;
    let Some(hold) = state.get("hold").filter(|hold| !hold.is_null()) else {
        return Ok(None);
    };
    let Some(hold) = hold.as_object() else {
        return Err(refusal("generation hold is not an object"));
    };
    let field = |key: &str| hold.get(key).cloned().unwrap_or(Value::Null);
    Ok(Some(json!({
        "task_id": field("task_id"),
        "session_id": field("session_id"),
        "set_at": field("set_at"),
        "expires_at": field("expires_at"),
        "first_seq": field("first_seq"),
        "expired": is_expired(hold.get("expires_at"), OffsetDateTime::from(now)),
    })))
}

/// The id of the generation whose id or sequence number is `reference`.
///
/// The reference is matched against the store's listing and never joined into a path.
pub fn find_generation(bin_dir: &Path, reference: &str) -> io::Result<String> {
    find_in(&bin_dir.join(STORE), reference)
}

/// Keep a generation past pruning until `until`, whatever later captures retain.
pub fn pin_generation(
    bin_dir: &Path,
    reference: &str,
    until: SystemTime,
    task_id: Option<&str>,
    session_id: Option<&str>,
    now: SystemTime,
) -> io::Result<()> {
    let moment = OffsetDateTime::from(now);
    let until = OffsetDateTime::from(until);
    check_expiry(until, moment, "pin expiry")?;
    locked(bin_dir, "pin generation", |_, store| {
        let id = find_in(store, reference)?;
        let mut state = load_state(store)?;
        let mut pins = owned_section(&state, "pins")?;
        if pins.contains_key(&id) {
            return Err(refusal(format!("generation {id} is already pinned")));
        }
        pins.insert(
            id,
            json!({
                "task_id": task_id,
                "session_id": session_id,
                "set_at": timestamp(moment),
                "until": timestamp(until),
            }),
        );
        state.insert("pins".into(), pins.into());
        write_state(store, state)
    })
}

/// Move a pin's `until`; its owner and set time stay as they were.
pub fn extend_pin(
    bin_dir: &Path,
    reference: &str,
    until: SystemTime,
    now: SystemTime,
) -> io::Result<()> {
    let until = OffsetDateTime::from(until);
    check_expiry(until, OffsetDateTime::from(now), "pin expiry")?;
    locked(bin_dir, "extend pin", |_, store| {
        let id = find_in(store, reference)?;
        let mut state = load_state(store)?;
        let mut pins = owned_section(&state, "pins")?;
        let Some(pin) = pins.get_mut(&id).and_then(Value::as_object_mut) else {
            return Err(refusal(format!("generation {id} is not pinned")));
        };
        pin.insert("until".into(), timestamp(until).into());
        state.insert("pins".into(), pins.into());
        write_state(store, state)
    })
}

/// Remove a generation's pin; true when one was stored.
pub fn unpin_generation(bin_dir: &Path, generation_id: &str) -> io::Result<bool> {
    if !bin_dir.join(STORE).exists() {
        return Ok(false);
    }
    locked(bin_dir, "unpin generation", |_, store| {
        let mut state = load_state(store)?;
        let mut pins = owned_section(&state, "pins")?;
        if pins.remove(generation_id).is_none() {
            return Ok(false);
        }
        state.insert("pins".into(), pins.into());
        write_state(store, state)?;
        Ok(true)
    })
}

/// The stored pins by generation id, each with whether its `until` has passed.
pub fn list_pins(bin_dir: &Path, now: SystemTime) -> io::Result<Map<String, Value>> {
    let store = bin_dir.join(STORE);
    if !store.exists() {
        return Ok(Map::new());
    }
    let moment = OffsetDateTime::from(now);
    let state = load_state(&store)?;
    let mut listed = Map::new();
    for (id, pin) in owned_section(&state, "pins")? {
        let Some(pin) = pin.as_object() else {
            continue;
        };
        let until = pin.get("until");
        let instant = until
            .and_then(Value::as_str)
            .and_then(super::parse_expiry)
            .ok_or_else(|| {
                refusal(format!(
                    "generation state has an invalid time: {}",
                    python_repr(until)
                ))
            })?;
        let field = |key: &str| pin.get(key).cloned().unwrap_or(Value::Null);
        listed.insert(
            id,
            json!({
                "task_id": field("task_id"),
                "session_id": field("session_id"),
                "set_at": field("set_at"),
                "until": field("until"),
                "expired": instant <= moment,
            }),
        );
    }
    Ok(listed)
}

/// Forbid promoting this version of a managed binary again; the first burn is kept.
pub fn burn_version(
    bin_dir: &Path,
    name: &str,
    version: &str,
    generation: Option<&str>,
    now: SystemTime,
) -> io::Result<()> {
    if !MANAGED_BIN_VERSION_PINS.iter().any(|pin| pin.name == name) {
        return Err(refusal(format!(
            "cannot burn {}: it is not a managed binary",
            quoted(name)
        )));
    }
    if version.is_empty() {
        return Err(refusal(format!(
            "cannot burn {}: the version is empty",
            quoted(name)
        )));
    }
    let burned_at = timestamp(OffsetDateTime::from(now));
    locked(bin_dir, "burn version", |_, store| {
        let mut state = load_state(store)?;
        let mut burned = owned_section(&state, "burned")?;
        let mut versions = owned_section(&burned, name)?;
        versions
            .entry(version)
            .or_insert_with(|| json!({ "burned_at": burned_at, "generation": generation }));
        burned.insert(name.into(), versions.into());
        state.insert("burned".into(), burned.into());
        write_state(store, state)
    })
}

/// Run `work` under the generation lock, reporting an OS failure as Python's
/// `could not <action>: <error>`; refusals and unreadable state pass through unchanged.
fn locked<T>(
    bin_dir: &Path,
    action: &str,
    work: impl FnOnce(&mut GenerationLock, &Path) -> io::Result<T>,
) -> io::Result<T> {
    let run = || {
        let mut lock = GenerationLock::acquire(bin_dir)?;
        let store = lock.bin_dir.join(STORE);
        work(&mut lock, &store)
    };
    run().map_err(|error| match error.kind() {
        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput | io::ErrorKind::WouldBlock => {
            error
        }
        _ => io::Error::new(error.kind(), format!("could not {action}: {error}")),
    })
}

fn refusal(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn check_expiry(expires_at: OffsetDateTime, now: OffsetDateTime, subject: &str) -> io::Result<()> {
    if expires_at <= now {
        return Err(refusal(format!(
            "{subject} {} is not later than now",
            timestamp(expires_at)
        )));
    }
    Ok(())
}

fn owned_section(parent: &Map<String, Value>, key: &str) -> io::Result<Map<String, Value>> {
    section(parent, key)
        .map(|value| value.cloned().unwrap_or_default())
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidData, message))
}

fn find_in(store: &Path, reference: &str) -> io::Result<String> {
    list_generations(store)?
        .into_iter()
        .find(|generation| generation.id == reference || generation.seq.to_string() == reference)
        .map(|generation| generation.id)
        .ok_or_else(|| refusal(format!("no generation matches {}", quoted(reference))))
}

/// The lowest sequence whose newest recording of an installed member holds its installed
/// bytes, else the next sequence (Python's `_hold_first_seq`).
fn first_held_sequence(
    bin_dir: &Path,
    state: &Map<String, Value>,
    managed: &[&str],
) -> io::Result<u64> {
    let generations = list_generations(&bin_dir.join(STORE))?;
    let mut sequences = Vec::new();
    for name in installed_members(bin_dir, managed.iter().copied()) {
        let Some(digest) = installed_digest(bin_dir, name)? else {
            continue;
        };
        let held = generations
            .iter()
            .rev()
            .find(|generation| generation.digest(name) == Some(digest.as_str()));
        if let Some(generation) = held {
            sequences.push(generation.seq);
        }
    }
    match sequences.into_iter().min() {
        Some(seq) => Ok(seq),
        None => next_sequence(state, &generations),
    }
}

/// Python's `str()` of a JSON value in a refusal: a string as-is and a missing value as `None`.
fn python_str(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".into(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

/// Python's `repr()` of a JSON value in a refusal, with strings quoted as [`quoted`] does.
fn python_repr(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => quoted(text),
        other => python_str(other),
    }
}

/// A value in single quotes with quotes, backslashes and control characters escaped, so a
/// refusal stays on one line. Python's `repr()` matches it except in how those are escaped.
fn quoted(value: &str) -> String {
    let mut text = String::with_capacity(value.len() + 2);
    text.push('\'');
    for character in value.chars() {
        if character == '\'' || character == '\\' || character.is_control() {
            text.extend(character.escape_debug());
        } else {
            text.push(character);
        }
    }
    text.push('\'');
    text
}
