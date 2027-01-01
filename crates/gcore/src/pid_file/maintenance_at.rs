//! Maintenance reservation relative to an already held daemon home.

use std::fs::File;
use std::io;
use std::path::Path;

use rustix::fd::AsFd;
use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, statat};
use rustix::io::Errno;

use super::{
    DirectClaim, LockFile, PidFileClaim, Role, acquire_direct_open, invalid, pid_blocks_claim,
    read_bounded_pid,
};

const PID: &str = "gobby.pid";
const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

/// Claim the normal maintenance singleton inside the held directory.
pub fn claim(home: impl AsFd, home_path: &Path) -> io::Result<Option<PidFileClaim>> {
    let lock = File::from(openat(
        &home,
        "gobby.pid.lock",
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    if !lock.metadata()?.is_file() {
        return Err(invalid("gobby.pid.lock must be a regular file"));
    }
    let result = acquire_direct_open(
        LockFile(lock),
        &home_path.join(PID),
        Role::Maintenance,
        false,
        None,
        || other_pid_alive(&home),
    )?;
    Ok(match result {
        DirectClaim::Acquired(claim) => Some(claim),
        DirectClaim::LockHeld(_) | DirectClaim::Refused => None,
    })
}

fn other_pid_alive(home: impl AsFd) -> io::Result<bool> {
    match statat(&home, PID, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => return Ok(false),
        Err(error) => return Err(error.into()),
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile => {
            return Ok(true);
        }
        Ok(_) => {}
    }
    match openat(home, PID, READ, Mode::empty()) {
        Err(Errno::NOENT) => Ok(false),
        Err(error) => Err(error.into()),
        Ok(file) => Ok(read_bounded_pid(File::from(file)).is_some_and(pid_blocks_claim)),
    }
}
