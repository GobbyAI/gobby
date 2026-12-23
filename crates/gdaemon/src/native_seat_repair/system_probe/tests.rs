#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::process::Command;

use super::*;

#[test]
fn system_probe_maps_kernel_states() {
    assert_eq!(started(ProcessState::Running(1.5)), Ok(1.5));
    assert_eq!(started(ProcessState::Zombie), Err(ProbeError::Gone));
    assert_eq!(started(ProcessState::Absent), Err(ProbeError::Gone));
    assert_eq!(
        started(ProcessState::Unreadable),
        Err(ProbeError::Unreadable)
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn system_probe_reads_own_process() {
    let probe = SystemProbe;
    let pid = std::process::id();
    assert_eq!(probe.start_time(pid).ok(), table::start_time(pid));
    assert!(!probe.name(pid).expect("own name").is_empty());
    let parent = std::os::unix::process::parent_id();
    assert_eq!(
        probe.ancestors(pid).expect("own ancestors").first(),
        Some(&parent)
    );
    assert_eq!(probe.argv_has(pid, "--no-such-argument-27005"), Ok(false));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn system_probe_reaped_child_is_gone() {
    let probe = SystemProbe;
    let mut child = Command::new("true").spawn().expect("spawn true");
    let pid = child.id();
    child.wait().expect("reap true");
    assert_eq!(probe.start_time(pid), Err(ProbeError::Gone));
    assert_eq!(probe.name(pid), Err(ProbeError::Gone));
    assert_eq!(probe.terminal_facts(pid), Err(ProbeError::Gone));
}

#[cfg(target_os = "macos")]
#[test]
fn system_probe_other_users_process_is_unreadable() {
    // SAFETY: geteuid takes nothing and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let probe = SystemProbe;
    assert_eq!(probe.start_time(1), Err(ProbeError::Unreadable));
    assert_eq!(probe.terminal_facts(1), Err(ProbeError::Unreadable));
}
