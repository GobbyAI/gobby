use std::io;
use std::process::Command;
use std::time::{Duration, Instant};

use super::*;

/// A stat read, the boot time and tick rate, and the state it gives.
type ParsedCase = (io::Result<String>, Option<(f64, u32)>, ProcessState);
/// A named failed read, the errno `kill(pid, 0)` answers (`None` when it succeeds), and
/// the state they give.
type FailedCase = (
    &'static str,
    fn() -> io::Result<String>,
    Option<i32>,
    ProcessState,
);

#[test]
fn process_state_linux_stat_keeps_absence_apart_from_refusal() {
    let timing = Some((1_000.0, 100));
    let stat = |state: &str| {
        Ok(format!(
            "7 (a) b) {state} 1 7 7 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 250 0"
        ))
    };
    // A readable stat decides alone; the signal probe must not run.
    let unasked = || -> io::Result<()> { panic!("signal probe ran for a readable stat") };
    let parsed: [ParsedCase; 5] = [
        (stat("S"), timing, ProcessState::Running(1_002.5)),
        (stat("Z"), timing, ProcessState::Zombie),
        (stat("X"), timing, ProcessState::Absent),
        (stat("S"), None, ProcessState::Unreadable),
        (stat("S"), Some((1_000.0, 0)), ProcessState::Unreadable),
    ];
    for (read, timing, expected) in parsed {
        assert_eq!(linux_process_state(read, timing, unasked), expected);
    }
    assert_eq!(
        linux_process_state(Ok("no name field".to_owned()), timing, unasked),
        ProcessState::Unreadable
    );
    // A failed read is absence only when kill(pid, 0) answers ESRCH.
    let not_found = || -> io::Result<String> { Err(io::ErrorKind::NotFound.into()) };
    let failed: [FailedCase; 6] = [
        (
            "ENOENT, process exists",
            not_found,
            None,
            ProcessState::Unreadable,
        ),
        (
            "ENOENT, signal denied",
            not_found,
            Some(libc::EPERM),
            ProcessState::Unreadable,
        ),
        (
            "ENOENT, no such process",
            not_found,
            Some(libc::ESRCH),
            ProcessState::Absent,
        ),
        (
            "ENOENT, probe refused",
            not_found,
            Some(libc::EINVAL),
            ProcessState::Unreadable,
        ),
        (
            "EACCES, process exists",
            || Err(io::ErrorKind::PermissionDenied.into()),
            None,
            ProcessState::Unreadable,
        ),
        (
            "ESRCH read, no such process",
            || Err(io::Error::from_raw_os_error(libc::ESRCH)),
            Some(libc::ESRCH),
            ProcessState::Absent,
        ),
    ];
    for (case, read, signal, expected) in failed {
        let probe = || signal.map_or(Ok(()), |errno| Err(io::Error::from_raw_os_error(errno)));
        assert_eq!(
            linux_process_state(read(), timing, probe),
            expected,
            "{case}"
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn process_state_reads_own_process_as_running() {
    let pid = std::process::id();
    assert_eq!(
        process_state(pid),
        ProcessState::Running(start_time(pid).expect("own start time"))
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn process_state_exited_child_is_definitely_not_running() {
    let mut child = Command::new("true").spawn().expect("spawn true");
    let pid = child.id();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut state = process_state(pid);
    while matches!(state, ProcessState::Running(_)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
        state = process_state(pid);
    }
    // Both report the unreaped child as a zombie: macOS through its KERN_PROC_PID entry.
    assert_eq!(state, ProcessState::Zombie);
    child.wait().expect("reap true");
    assert_eq!(process_state(pid), ProcessState::Absent);
}

#[cfg(target_os = "macos")]
#[test]
fn process_state_macos_status_and_errors() {
    use super::platform::bsd_state;
    assert_eq!(bsd_state(Ok((5, 9.0))), ProcessState::Zombie);
    assert_eq!(bsd_state(Ok((2, 9.0))), ProcessState::Running(9.0));
    assert_eq!(
        bsd_state(Err(io::Error::from_raw_os_error(libc::ESRCH))),
        ProcessState::Absent
    );
    assert_eq!(
        bsd_state(Err(io::Error::from_raw_os_error(libc::EPERM))),
        ProcessState::Unreadable
    );
    assert_eq!(
        bsd_state(Err(io::Error::from_raw_os_error(0))),
        ProcessState::Unreadable
    );
}

#[cfg(target_os = "macos")]
#[test]
fn process_state_macos_other_users_process_is_unreadable() {
    // SAFETY: geteuid takes nothing and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    // launchd runs as root, so the kernel answers EPERM to everyone else.
    assert_eq!(process_state(1), ProcessState::Unreadable);
}

/// Waits for `child` to exit and leaves it unreaped, through `waitid` with `WNOWAIT`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wait_unreaped(child: &std::process::Child) -> io::Result<()> {
    loop {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: `info` is a writable siginfo_t, and the pid is this test's own unreaped child.
        let answer = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id(),
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if answer == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// A zombie keeps the start time it had while it ran, bit for bit, because a recorded start
/// time is compared with `==`; and its parent and name still read.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_zombie_reads_the_start_time_it_had_while_running() -> io::Result<()> {
    let mut child = Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let live = start_time(pid);
    drop(child.stdin.take());
    let exited = wait_unreaped(&child);
    let dead = start_time(pid);
    let state = process_state(pid);
    let info = crate::process_identity::process_info(pid);
    child.wait()?;
    exited?;
    assert!(live.is_some(), "the running child's start time reads");
    assert_eq!(
        dead.map(f64::to_bits),
        live.map(f64::to_bits),
        "the same start time"
    );
    assert_eq!(state, ProcessState::Zombie);
    let info = info.ok_or_else(|| io::Error::other("the zombie's process info"))?;
    assert_eq!(info.parent, Some(std::process::id()), "its parent");
    assert_eq!(info.name, "cat", "its name");
    Ok(())
}

/// A running process reads the same start time through `proc_pidinfo` and through its
/// `KERN_PROC_PID` entry, so a zombie's start time is on the live path's clock.
#[cfg(target_os = "macos")]
#[test]
fn process_state_macos_both_reads_agree_on_a_running_process() -> io::Result<()> {
    use crate::process_identity::macos::kernel_entry;

    let own = std::process::id();
    let entry = kernel_entry(own)?.ok_or_else(|| io::Error::other("no entry"))?;
    assert!(!entry.zombie);
    assert_eq!(
        Some(entry.started.to_bits()),
        start_time(own).map(f64::to_bits)
    );
    let info = crate::process_identity::process_info(own)
        .ok_or_else(|| io::Error::other("no process info"))?;
    assert_eq!((Some(entry.parent), entry.name), (info.parent, info.name));
    Ok(())
}

/// Z1: a pid `proc_pidinfo` did not find is a zombie only when its entry says so; no entry is
/// absent, and every other answer refuses.
#[cfg(target_os = "macos")]
#[test]
fn process_state_macos_an_unfound_pid_is_a_zombie_only_by_its_entry() {
    use super::platform::unfound_state;
    use crate::process_identity::macos::KernelEntry;

    let entry = |zombie| KernelEntry {
        parent: 1,
        name: "true".to_owned(),
        started: 9.0,
        zombie,
    };
    assert_eq!(unfound_state(Ok(None)), ProcessState::Absent);
    assert_eq!(unfound_state(Ok(Some(entry(true)))), ProcessState::Zombie);
    assert_eq!(
        unfound_state(Ok(Some(entry(false)))),
        ProcessState::Unreadable
    );
    assert_eq!(
        unfound_state(Err(io::Error::from_raw_os_error(libc::EPERM))),
        ProcessState::Unreadable
    );
}

/// Z1: an entry counts only when the kernel filled it whole for the pid asked; none at all is
/// no process, and a short answer or another pid's is an error.
#[cfg(target_os = "macos")]
#[test]
fn process_state_macos_a_kernel_entry_is_checked_before_it_is_read() {
    use crate::process_identity::macos::{KinfoProc, decode};

    // SAFETY: KinfoProc is integers throughout, so all zeroes is a valid value.
    let mut raw: KinfoProc = unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
    raw.pid = 77;
    raw.parent = 1;
    raw.status = 5;
    raw.started = libc::timeval {
        tv_sec: 1_766_998_000,
        tv_usec: 250_000,
    };
    let whole = std::mem::size_of::<KinfoProc>();
    assert!(matches!(decode(0, &raw, 77), Ok(None)), "no entry");
    assert!(decode(whole - 1, &raw, 77).is_err(), "short");
    assert!(decode(whole, &raw, 78).is_err(), "another pid");
    let entry = decode(whole, &raw, 77).ok().flatten();
    assert_eq!(
        entry.map(|entry| (entry.parent, entry.started, entry.zombie)),
        Some((1, 1_766_998_000.25, true))
    );
}
