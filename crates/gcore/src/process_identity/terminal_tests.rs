use std::ffi::{CStr, CString};
use std::sync::Mutex;

use super::terminal_facts;

/// A pid no live process holds on the supported platforms.
const ABSENT_PID: u32 = 0x7fff_fff0;

/// `ptsname` returns a static buffer, so concurrent tests take turns.
static PTSNAME: Mutex<()> = Mutex::new(());

#[test]
fn terminal_facts_reads_own_group() {
    let own = std::process::id();
    // SAFETY: getpgrp has no preconditions.
    let group = unsafe { libc::getpgrp() } as u32;
    assert_eq!(terminal_facts(own).map(|facts| facts.pgid), Some(group));
    assert_eq!(terminal_facts(ABSENT_PID), None);
}

#[test]
fn terminal_facts_reports_pty_name_and_foreground_group() {
    let seat = PtySeat::start();
    let facts = terminal_facts(seat.child);
    assert_eq!(facts.as_ref().map(|facts| facts.pgid), Some(seat.child));
    assert_eq!(
        facts.as_ref().and_then(|facts| facts.foreground_group),
        Some(seat.child)
    );
    assert_eq!(
        facts.and_then(|facts| facts.tty),
        Some(seat.slave.to_str().expect("utf-8 pty name").to_owned())
    );
    assert_eq!(terminal_facts(ABSENT_PID), None);
}

/// A child that leads its own session on a fresh pty, with its group in the foreground.
struct PtySeat {
    child: u32,
    slave: CString,
    master: libc::c_int,
    release: libc::c_int,
}

impl PtySeat {
    fn start() -> Self {
        // SAFETY: plain libc calls on descriptors this fixture owns.
        unsafe {
            let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(master >= 0, "posix_openpt");
            assert_eq!(libc::grantpt(master), 0, "grantpt");
            assert_eq!(libc::unlockpt(master), 0, "unlockpt");
            let slave = {
                let _turn = PTSNAME.lock().expect("ptsname lock");
                let name = libc::ptsname(master);
                assert!(!name.is_null(), "ptsname");
                CStr::from_ptr(name).to_owned()
            };
            let mut ready = [0; 2];
            let mut release = [0; 2];
            assert_eq!(libc::pipe(ready.as_mut_ptr()), 0, "ready pipe");
            assert_eq!(libc::pipe(release.as_mut_ptr()), 0, "release pipe");
            let child = libc::fork();
            assert!(child >= 0, "fork");
            if child == 0 {
                // Only async-signal-safe calls run between fork and _exit.
                let status = seat_child(&slave, ready[1], release[0]);
                libc::_exit(status);
            }
            libc::close(ready[1]);
            libc::close(release[0]);
            let seat = Self {
                child: child as u32,
                slave,
                master,
                release: release[1],
            };
            let mut poll = libc::pollfd {
                fd: ready[0],
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(libc::poll(&mut poll, 1, 5_000), 1, "child ready within 5 s");
            let mut byte = 0u8;
            assert_eq!(
                libc::read(ready[0], (&raw mut byte).cast(), 1),
                1,
                "ready byte"
            );
            libc::close(ready[0]);
            assert_eq!(
                byte, b'r',
                "child acquired the pty as its controlling terminal"
            );
            seat
        }
    }
}

/// Runs in the forked child: lead a session, take the pty, and wait for release.
unsafe fn seat_child(slave: &CStr, ready: libc::c_int, release: libc::c_int) -> libc::c_int {
    // SAFETY: async-signal-safe calls on descriptors inherited from the fixture.
    unsafe {
        let outcome = if libc::setsid() < 0 {
            b'e'
        } else {
            let fd = libc::open(slave.as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
            if fd < 0
                || libc::ioctl(fd, libc::TIOCSCTTY as _, 0) != 0
                || libc::tcsetpgrp(fd, libc::getpid()) != 0
            {
                b'e'
            } else {
                b'r'
            }
        };
        libc::write(ready, (&raw const outcome).cast(), 1);
        let mut byte = 0u8;
        libc::read(release, (&raw mut byte).cast(), 1);
        i32::from(outcome != b'r')
    }
}

impl Drop for PtySeat {
    fn drop(&mut self) {
        // SAFETY: the child pid and descriptors belong to this fixture.
        unsafe {
            libc::close(self.release);
            libc::kill(self.child as libc::pid_t, libc::SIGKILL);
            let mut status = 0;
            libc::waitpid(self.child as libc::pid_t, &mut status, 0);
            libc::close(self.master);
        }
    }
}
