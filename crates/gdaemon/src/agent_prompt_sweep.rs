//! Dormant per-machine cleanup of temporary launch prompt files.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, open, statat, unlinkat};

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const MAX_AGE: Duration = Duration::from_secs(3600);

/// Sweep the supplied prompt directory and return the number of entries removed.
/// Refuses a symlinked prompt directory and skips entries other than regular files.
pub fn sweep_prompt_files(prompt_dir: &Path, now: SystemTime) -> usize {
    let (Some(parent), Some(name)) = (prompt_dir.parent(), prompt_dir.file_name()) else {
        return 0;
    };
    // Rebuild the leaf so a trailing slash or dot cannot bypass O_NOFOLLOW.
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let Ok(directory) = open(parent.join(name), flags, Mode::empty()) else {
        return 0;
    };
    let Ok(entries) = Dir::read_from(&directory) else {
        return 0;
    };

    let cutoff = unix_nanos(now) - duration_nanos(MAX_AGE);
    let mut removed = 0;
    for entry in entries.map_while(Result::ok) {
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let Ok(stat) = statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW) else {
            continue;
        };
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            continue;
        }
        let modified =
            i128::from(stat.st_mtime) * NANOS_PER_SECOND + i128::from(stat.st_mtime_nsec);
        if modified < cutoff && unlinkat(&directory, name, AtFlags::empty()).is_ok() {
            removed += 1;
        }
    }
    if removed > 0 {
        tracing::info!(target: "gobby.agents", removed, "Cleaned up stale prompt files");
    }
    removed
}

fn unix_nanos(time: SystemTime) -> i128 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => duration_nanos(elapsed),
        Err(before_epoch) => -duration_nanos(before_epoch.duration()),
    }
}

fn duration_nanos(duration: Duration) -> i128 {
    i128::from(duration.as_secs()) * NANOS_PER_SECOND + i128::from(duration.subsec_nanos())
}

#[cfg(test)]
mod tests;
