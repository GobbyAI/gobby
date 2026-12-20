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
    // Linux reports the unreaped child as a zombie; macOS answers ESRCH for it.
    assert!(
        matches!(state, ProcessState::Zombie | ProcessState::Absent),
        "{state:?}"
    );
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
