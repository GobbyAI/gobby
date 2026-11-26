//! Leaves the child only stdio: every other descriptor closes at its exec.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::Command;

pub(super) fn apply(command: &mut Command) -> io::Result<()> {
    let seal = Seal::choose()?;
    // SAFETY: the closure runs only in the fork child before exec. It reads
    // captured state, allocates nothing, and calls only async-signal-safe
    // descriptor operations.
    unsafe {
        command.pre_exec(move || seal.run());
    }
    Ok(())
}

/// How the fork child marks its descriptors, chosen before fork.
#[derive(Debug, PartialEq, Eq)]
enum Seal {
    /// One `close_range` call over 3 and up, which this process has just
    /// made successfully on a descriptor of its own. The descriptors listed
    /// from /dev/fd before fork are kept as the fallback: should the child's
    /// call still fail, the child marks each listed descriptor instead. The
    /// listing is `None` when /dev/fd cannot be read; only then does a
    /// failing child call fail the spawn, so no descriptor is left unmarked.
    Range(Option<Vec<i32>>),
    /// The descriptors listed from /dev/fd, each marked in turn.
    Listed(Vec<i32>),
}

impl Seal {
    fn choose() -> io::Result<Self> {
        Self::choose_from(close_range_serves(), open_descriptors)
    }

    /// `close_range` when the probe passed, with the listing as its
    /// fallback where /dev/fd can be read. When the probe failed, or where
    /// the call does not exist, the listing alone, and a listing error
    /// fails the spawn.
    fn choose_from(
        range_serves: bool,
        list: impl FnOnce() -> io::Result<Vec<i32>>,
    ) -> io::Result<Self> {
        if range_serves {
            Ok(Self::Range(list().ok()))
        } else {
            Ok(Self::Listed(list()?))
        }
    }

    fn run(&self) -> io::Result<()> {
        self.run_with(close_range_cloexec)
    }

    /// Runs in the fork child: `range` stands for the `close_range` call.
    /// Nothing here allocates; the listing was taken before fork.
    fn run_with(&self, range: fn(u32, u32) -> io::Result<()>) -> io::Result<()> {
        match self {
            Self::Range(listed) => match (range(3, u32::MAX), listed) {
                (Ok(()), _) => Ok(()),
                (Err(_), Some(open)) => mark_listed(open),
                (Err(error), None) => Err(error),
            },
            Self::Listed(open) => mark_listed(open),
        }
    }
}

/// Where `close_range` does not exist, the call is refused, so a seal that
/// still holds a range falls back to its listing.
#[cfg(not(target_os = "linux"))]
fn close_range_cloexec(_first: u32, _last: u32) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(not(target_os = "linux"))]
fn close_range_serves() -> bool {
    false
}

/// Marks `first..=last` close-on-exec with one `close_range` call.
#[cfg(target_os = "linux")]
fn close_range_cloexec(first: u32, last: u32) -> io::Result<()> {
    // SAFETY: this syscall changes only descriptor flags in the range given.
    let result = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            first,
            last,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Whether `close_range` with close-on-exec succeeds here. The probe runs on
/// a descriptor std opened close-on-exec, so success changes nothing; a
/// kernel without the call or the flag, or a filter that refuses it, answers
/// false.
#[cfg(target_os = "linux")]
fn close_range_serves() -> bool {
    use std::os::fd::AsRawFd;

    let Ok(probe) = std::fs::File::open("/dev/null") else {
        return false;
    };
    let Ok(fd) = u32::try_from(probe.as_raw_fd()) else {
        return false;
    };
    close_range_cloexec(fd, fd).is_ok()
}

/// This process's open descriptors from 3 up, listed before fork because a
/// directory read allocates. Walking only these, not every number below the
/// descriptor limit, keeps the spawn fast under a limit of a million or more.
/// A descriptor another thread opens without close-on-exec between this
/// listing and the fork is not in the list.
fn open_descriptors() -> io::Result<Vec<i32>> {
    let mut open = Vec::new();
    for entry in std::fs::read_dir("/dev/fd")? {
        if let Some(fd) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
            .filter(|fd| *fd > 2)
        {
            open.push(fd);
        }
    }
    Ok(open)
}

/// Marks each listed descriptor close-on-exec. Marking, not closing, keeps
/// std's exec-status pipe open until exec reports its outcome.
fn mark_listed(open: &[i32]) -> io::Result<()> {
    for &fd in open {
        // SAFETY: fcntl is async-signal-safe and checks each integer descriptor.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            let error = io::Error::last_os_error();
            // The listing's own directory descriptor is closed by now.
            if error.raw_os_error() == Some(libc::EBADF) {
                continue;
            }
            return Err(error);
        }
        if flags & libc::FD_CLOEXEC != 0 {
            continue;
        }
        // SAFETY: the descriptor is open in this fork child; its flags are kept
        // and close-on-exec is added.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Seal;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    fn refused(_first: u32, _last: u32) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::EINVAL))
    }

    fn served(_first: u32, _last: u32) -> io::Result<()> {
        Ok(())
    }

    fn unreadable() -> io::Result<Vec<i32>> {
        Err(io::Error::from_raw_os_error(libc::ENOENT))
    }

    /// A descriptor the child could inherit: dup leaves it without close-on-exec.
    fn inheritable() -> OwnedFd {
        // SAFETY: dup takes and returns plain integers.
        let raw = unsafe { libc::dup(2) };
        assert!(raw > 2, "dup failed: {}", io::Error::last_os_error());
        // SAFETY: `raw` was just returned by dup and nothing else owns it.
        unsafe { OwnedFd::from_raw_fd(raw) }
    }

    fn closes_on_exec(fd: &OwnedFd) -> bool {
        // SAFETY: fcntl reads the flags of a descriptor this test owns.
        let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0, "F_GETFD failed: {}", io::Error::last_os_error());
        flags & libc::FD_CLOEXEC != 0
    }

    #[test]
    fn seal_choice_takes_the_listing_alone_when_the_close_range_probe_fails() {
        assert_eq!(
            Seal::choose_from(false, || Ok(vec![7, 9])).expect("a listing"),
            Seal::Listed(vec![7, 9])
        );
        let error = Seal::choose_from(false, unreadable).expect_err("no seal without a listing");
        assert_eq!(error.raw_os_error(), Some(libc::ENOENT));
    }

    #[test]
    fn seal_choice_keeps_the_listing_beside_close_range_when_the_probe_passes() {
        assert_eq!(
            Seal::choose_from(true, || Ok(vec![7, 9])).expect("a range"),
            Seal::Range(Some(vec![7, 9]))
        );
        assert_eq!(
            Seal::choose_from(true, unreadable).expect("a range without /dev/fd"),
            Seal::Range(None)
        );
    }

    #[test]
    fn a_refused_child_close_range_falls_back_to_the_listing() {
        let fd = inheritable();
        let seal = Seal::Range(Some(vec![fd.as_raw_fd()]));
        seal.run_with(served).expect("a served range");
        assert!(
            !closes_on_exec(&fd),
            "a served range leaves the listing unused"
        );
        seal.run_with(refused).expect("the listing serves");
        assert!(closes_on_exec(&fd), "the listed descriptor is marked");
    }

    #[test]
    fn a_refused_child_close_range_without_a_listing_fails_the_seal() {
        let error = Seal::Range(None)
            .run_with(refused)
            .expect_err("nothing is left to mark the descriptors");
        assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
    }

    #[test]
    fn a_child_whose_close_range_is_refused_inherits_no_listed_descriptor() {
        let fd = inheritable();
        let seal = Seal::choose_from(true, super::open_descriptors).expect("a range");
        assert!(
            matches!(&seal, Seal::Range(Some(listed)) if listed.contains(&fd.as_raw_fd())),
            "the range keeps a listing holding the descriptor: {seal:?}"
        );
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(format!(
            "if [ -e /dev/fd/{} ]; then echo open; else echo closed; fi",
            fd.as_raw_fd()
        ));
        // SAFETY: the closure runs only in the fork child before exec and
        // allocates nothing: the listing was taken above.
        unsafe {
            command.pre_exec(move || seal.run_with(refused));
        }
        let output = command.output().expect("the child runs");
        assert!(
            output.status.success(),
            "the child exits cleanly: {output:?}"
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "closed\n");
    }
}
