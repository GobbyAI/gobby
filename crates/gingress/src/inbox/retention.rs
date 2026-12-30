//! Bounded, clock-explicit retention passes over the hook inbox directories.
//!
//! Ports `hooks/envelope_dedupe.py` (processed markers), `hooks/inbox_maintenance.py`
//! (orphaned ghook temp files) and `hooks/quarantine_retention.py`. Every pass is blocking
//! and runs no schedule of its own; an entry exactly at its cutoff is retained.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, NaiveDateTime, Utc};
use gobby_core::hook_ledger;

#[cfg(unix)]
mod quarantine;
#[cfg(unix)]
pub use quarantine::{NodeHookInbox, QuarantineDirectory};

/// Python `PROCESSED_MARKER_RETENTION_SECONDS`.
pub const PROCESSED_MARKER_RETENTION: Duration = Duration::from_secs(86_400);
/// Python `ORPHANED_TEMP_RETENTION_SECONDS`.
pub const ORPHANED_TEMP_RETENTION: Duration = Duration::from_secs(3_600);
/// Python `ORPHANED_TEMP_PRUNE_MAX_ENTRIES`.
pub const ORPHANED_TEMP_PRUNE_MAX_ENTRIES: usize = 100_000;
/// Python `HOOK_QUARANTINE_RETENTION_WINDOW`.
pub const QUARANTINE_RETENTION: Duration = Duration::from_secs(86_400);
/// Python `HOOK_QUARANTINE_PRUNE_MAX_ENTRIES`.
pub const QUARANTINE_PRUNE_MAX_ENTRIES: usize = 100_000;

/// Python `INBOX_CLAIM_SUFFIX`: a delivery-receipt claim, restored and never pruned.
const INBOX_CLAIM_SUFFIX: &str = ".claimed.tmp";
const META_SUFFIX: &str = ".meta.json";

/// What one bounded prune pass over a directory did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DirectoryPrune {
    pub examined: usize,
    pub deleted: usize,
    /// True when the pass stopped at its entry bound with the directory unfinished.
    pub truncated: bool,
}

/// Deletes processed envelope markers older than 24 hours under the writers' lock shards.
pub fn prune_processed_markers(dir: &Path, now: SystemTime, limit: usize) -> DirectoryPrune {
    let cutoff = unix_seconds(now) - PROCESSED_MARKER_RETENTION.as_secs_f64();
    let result = hook_ledger::prune(dir, cutoff, limit);
    DirectoryPrune {
        examined: result.examined,
        deleted: result.deleted,
        truncated: result.truncated,
    }
}

/// Deletes ghook atomic-write temp files a dead writer left behind for over an hour.
///
/// Only `.tmp` names other than receipt claims are candidates: a pending envelope shares the
/// directory and is legitimately older than any window whenever the daemon was down. A
/// candidate regular file newer than the cutoff stays outside the bound; every other entry
/// read counts toward it.
pub fn prune_inbox_temps(dir: &Path, now: SystemTime, limit: usize) -> DirectoryPrune {
    let Some(cutoff) = now.checked_sub(ORPHANED_TEMP_RETENTION) else {
        return DirectoryPrune::default();
    };
    let mut result = DirectoryPrune::default();
    let Ok(entries) = fs::read_dir(dir) else {
        return result;
    };
    let mut counted = 0;
    let mut expired: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            break;
        };
        let path = entry.path();
        let selected = is_orphaned_temp_name(&entry.file_name().to_string_lossy());
        let modified = if selected { regular_mtime(&path) } else { None };
        let stale = modified.is_some_and(|modified| modified < cutoff);
        if modified.is_none() || stale {
            if counted >= limit {
                result.truncated = true;
                break;
            }
            counted += 1;
        }
        result.examined += 1;
        if stale {
            expired.push(path);
        }
    }
    for path in expired {
        // Re-check before unlinking: a writer may have replaced the entry since the scan.
        if regular_mtime(&path).is_some_and(|modified| modified < cutoff)
            && fs::remove_file(&path).is_ok()
        {
            result.deleted += 1;
        }
    }
    result
}

/// Deletes quarantined envelopes older than 24 hours, payload and sidecar together.
///
/// Age comes from the sidecar's `quarantined_at`, falling back to the payload's and then the
/// sidecar's mtime. Every entry read counts toward the bound; `deleted` counts files.
pub fn prune_quarantine(dir: &Path, now: SystemTime, limit: usize) -> DirectoryPrune {
    let Some(cutoff) = now.checked_sub(QUARANTINE_RETENTION) else {
        return DirectoryPrune::default();
    };
    let mut result = DirectoryPrune::default();
    let Ok(entries) = fs::read_dir(dir) else {
        return result;
    };
    let mut seen = BTreeSet::new();
    for entry in entries {
        let Ok(entry) = entry else {
            break;
        };
        if result.examined >= limit {
            result.truncated = true;
            break;
        }
        result.examined += 1;
        // An undecodable name counts but is skipped: a lossy spelling could name another pair.
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(payload) = quarantine_payload_name(&name) else {
            continue;
        };
        if seen.insert(payload.to_owned()) {
            result.deleted += prune_quarantine_pair(dir, payload, cutoff);
        }
    }
    result
}

fn is_orphaned_temp_name(name: &str) -> bool {
    name.ends_with(".tmp") && !name.ends_with(INBOX_CLAIM_SUFFIX)
}

fn quarantine_payload_name(name: &str) -> Option<&str> {
    match name.strip_suffix(META_SUFFIX) {
        Some(payload) => payload.ends_with(".json").then_some(payload),
        None => name.ends_with(".json").then_some(name),
    }
}

fn prune_quarantine_pair(dir: &Path, payload: &str, cutoff: SystemTime) -> usize {
    let payload_path = dir.join(payload);
    let meta_path = dir.join(format!("{payload}{META_SUFFIX}"));
    let timestamp = sidecar_quarantined_at(&meta_path)
        .or_else(|| fs::metadata(&payload_path).and_then(|m| m.modified()).ok())
        .or_else(|| fs::metadata(&meta_path).and_then(|m| m.modified()).ok());
    if timestamp.is_none_or(|timestamp| timestamp >= cutoff) {
        return 0;
    }
    [payload_path, meta_path]
        .iter()
        .filter(|path| fs::remove_file(path).is_ok())
        .count()
}

fn sidecar_quarantined_at(meta_path: &Path) -> Option<SystemTime> {
    let text = fs::read_to_string(meta_path).ok()?;
    let payload: serde_json::Value = serde_json::from_str(&text).ok()?;
    parse_quarantined_at(payload.as_object()?.get("quarantined_at")?.as_str()?)
}

/// Python `datetime.fromisoformat`, with a naive value read as UTC.
fn parse_quarantined_at(value: &str) -> Option<SystemTime> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(parsed.into());
    }
    ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(value, format).ok())
        .map(|naive| DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc).into())
}

fn regular_mtime(path: &Path) -> Option<SystemTime> {
    let metadata = fs::symlink_metadata(path).ok()?;
    metadata
        .is_file()
        .then(|| metadata.modified().ok())
        .flatten()
}

fn unix_seconds(now: SystemTime) -> f64 {
    match now.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_secs_f64(),
        Err(before) => -before.duration().as_secs_f64(),
    }
}
