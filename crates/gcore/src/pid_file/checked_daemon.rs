//! The singleton identity a caller must prove before committing a checked stop.

use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{
    LockFile, current_boot_id, daemon_record_identity, decode_record, read_lock_bytes,
    record_value, suffixed, try_lock,
};
use crate::process_identity::process_birth_identity;
use crate::process_identity::table::{ProcessState, process_ids, process_state};

#[cfg(test)]
mod tests;

pub(super) const BIRTH_TIME_KEY: &str = "birth_time_bits";

/// A daemon process and the singleton generation it owns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckedDaemonIdentity {
    pub pid: u32,
    pub boot_id: String,
    /// Decimal text preserves the full range of generations in singleton records.
    pub generation: String,
    /// Exact bits of the process birth time in Unix seconds, as observed by the platform.
    pub birth_time_bits: u64,
}

/// Whether the process of a [`CheckedDaemonIdentity`] still runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessPresence {
    Same,
    /// It exited, or its PID belongs to a process with another birth time.
    Gone,
    /// The platform reported too little to decide.
    Unknown,
}

impl CheckedDaemonIdentity {
    /// Observes the process itself. Its singleton can be released while it still runs.
    pub fn presence(&self) -> ProcessPresence {
        match process_state(self.pid) {
            ProcessState::Absent | ProcessState::Zombie => ProcessPresence::Gone,
            // Use the same birth reader as the singleton. The timestamps
            // returned by the generic process table can round differently.
            ProcessState::Running(_) => match process_birth_identity(self.pid) {
                Some(current) if current.created_at.to_bits() == self.birth_time_bits => {
                    ProcessPresence::Same
                }
                Some(_) => ProcessPresence::Gone,
                None => ProcessPresence::Unknown,
            },
            ProcessState::Unreadable => match process_ids() {
                Some(pids) if !pids.contains(&self.pid) => ProcessPresence::Gone,
                _ => ProcessPresence::Unknown,
            },
        }
    }
}

/// Reads a live daemon identity from an unchanged, held singleton record.
/// Records without a published birth time remain readable for status and maintenance.
/// They are ineligible for checked shutdown.
///
/// # Errors
///
/// Returns an I/O error if the singleton record or its lock cannot be inspected.
pub fn read_checked_daemon(pid_file: &Path) -> io::Result<Option<CheckedDaemonIdentity>> {
    let mut file = match File::open(suffixed(pid_file, ".lock")) {
        Ok(file) => LockFile(file),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if try_lock(&file)? {
        return Ok(None);
    }

    let raw = read_lock_bytes(&mut file)?;
    let Some(record) = decode_record(&raw) else {
        return Ok(None);
    };
    let Some((pid, generation)) = daemon_record_identity(pid_file, &record) else {
        return Ok(None);
    };
    let Some(birth_time_bits) = record_value(&record, BIRTH_TIME_KEY).and_then(|v| v.as_u64())
    else {
        return Ok(None);
    };
    if live_birth_time_bits(pid) != Some(birth_time_bits)
        || read_lock_bytes(&mut file)? != raw
        || try_lock(&file)?
    {
        return Ok(None);
    }

    Ok(Some(CheckedDaemonIdentity {
        pid,
        boot_id: current_boot_id().into(),
        generation: generation.to_string(),
        birth_time_bits,
    }))
}

/// Reads the decimal generation of the recorded live daemon without touching the singleton lock,
/// so it never refuses a daemon that is claiming the singleton at that moment.
///
/// This proves no lock holder. Confirm the result with [`read_checked_daemon`].
///
/// # Errors
///
/// Returns an I/O error if the singleton record cannot be read.
pub fn recorded_daemon_generation(pid_file: &Path) -> io::Result<Option<String>> {
    let mut file = match File::open(suffixed(pid_file, ".lock")) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let raw = read_lock_bytes(&mut file)?;
    // The checksum rejects a half-written record.
    let Some((_, generation)) =
        decode_record(&raw).and_then(|record| daemon_record_identity(pid_file, &record))
    else {
        return Ok(None);
    };
    Ok((read_lock_bytes(&mut file)? == raw).then(|| generation.to_string()))
}

pub(super) fn live_birth_time_bits(pid: u32) -> Option<u64> {
    let birth = process_birth_identity(pid)?.created_at;
    (birth.is_finite() && birth > 0.0).then_some(birth.to_bits())
}
