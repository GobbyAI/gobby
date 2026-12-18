//! Dormant generation-store state writes: the window hold, generation pins and burned versions.
//!
//! Each writer keeps GEN-ROLLBACK's on-disk state format, so a hold, pin or burn written by
//! either implementation is read and changed by the other.

use std::io;
use std::path::Path;
use std::time::SystemTime;

use serde_json::{Map, Value};

#[cfg(test)]
mod tests;

fn unported() -> io::Error {
    io::Error::other("generation state writes are not ported yet")
}

/// Keep the generations a rollback needs until `expires_at`; returns the hold token.
pub fn set_hold(
    _bin_dir: &Path,
    _task_id: &str,
    _session_id: &str,
    _expires_at: SystemTime,
    _now: SystemTime,
) -> io::Result<String> {
    Err(unported())
}

/// Move the stored hold's expiry; only the holder's token may do so.
pub fn extend_hold(
    _bin_dir: &Path,
    _token: &str,
    _expires_at: SystemTime,
    _now: SystemTime,
) -> io::Result<()> {
    Err(unported())
}

/// Remove the stored hold; true when one was stored.
pub fn clear_hold(_bin_dir: &Path) -> io::Result<bool> {
    Err(unported())
}

/// The stored hold without its token, or `None` when none is stored.
pub fn hold_status(_bin_dir: &Path, _now: SystemTime) -> io::Result<Option<Value>> {
    Err(unported())
}

/// The id of the generation whose id or sequence number is `reference`.
pub fn find_generation(_bin_dir: &Path, _reference: &str) -> io::Result<String> {
    Err(unported())
}

/// Keep a generation past pruning until `until`, whatever later captures retain.
pub fn pin_generation(
    _bin_dir: &Path,
    _reference: &str,
    _until: SystemTime,
    _task_id: Option<&str>,
    _session_id: Option<&str>,
    _now: SystemTime,
) -> io::Result<()> {
    Err(unported())
}

/// Move a pin's `until`; its owner and set time stay as they were.
pub fn extend_pin(
    _bin_dir: &Path,
    _reference: &str,
    _until: SystemTime,
    _now: SystemTime,
) -> io::Result<()> {
    Err(unported())
}

/// Remove a generation's pin; true when one was stored.
pub fn unpin_generation(_bin_dir: &Path, _generation_id: &str) -> io::Result<bool> {
    Err(unported())
}

/// The stored pins by generation id, each with whether its `until` has passed.
pub fn list_pins(_bin_dir: &Path, _now: SystemTime) -> io::Result<Map<String, Value>> {
    Err(unported())
}

/// Forbid promoting this version of a managed binary again; the first burn is kept.
pub fn burn_version(
    _bin_dir: &Path,
    _name: &str,
    _version: &str,
    _generation: Option<&str>,
    _now: SystemTime,
) -> io::Result<()> {
    Err(unported())
}
