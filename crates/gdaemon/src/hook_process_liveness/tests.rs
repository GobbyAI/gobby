use gobby_core::admission::ProcessStart;
use gobby_core::process_identity::ProcessInfo;
use gobby_ingress::sessions::cli_claim::ProcessLiveness;

use super::{SystemLiveness, dead};
use crate::front_door::peer_identity::{AcceptedTuple, ProcessTable};

/// This test process's start, as the host's process table reads it. Only the macOS and
/// Linux readers read a start; elsewhere every start is unreadable.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn own_start() -> f64 {
    crate::front_door::peer_identity::SystemTable
        .start(std::process::id())
        .expect("the test process's own start is readable")
        .legacy_seconds()
}

/// A process table that can read no process's start.
struct Unreadable;

impl ProcessTable for Unreadable {
    fn socket_owners(&self, _tuple: AcceptedTuple) -> Option<Vec<u32>> {
        None
    }

    fn start(&self, _pid: u32) -> Option<ProcessStart> {
        None
    }

    fn info(&self, _pid: u32) -> Option<ProcessInfo> {
        None
    }

    fn real_uid(&self, _pid: u32) -> Option<u32> {
        None
    }

    fn own_uid(&self) -> u32 {
        u32::MAX
    }

    fn effective_uid(&self, _pid: u32) -> Option<u32> {
        None
    }

    fn own_euid(&self) -> u32 {
        u32::MAX
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn the_running_process_is_alive_with_or_without_its_start() {
    let pid = std::process::id();
    assert!(!SystemLiveness.is_dead(pid, None));
    assert!(!SystemLiveness.is_dead(pid, Some(own_start())));
    assert!(!SystemLiveness.is_dead(pid, Some(own_start() + 0.5)));
    assert!(!SystemLiveness.is_dead(pid, Some(f64::NAN)));
    assert!(!SystemLiveness.is_dead(pid, Some(f64::INFINITY)));
}

#[cfg(unix)]
#[test]
fn an_exited_and_reaped_child_is_dead() {
    let mut child = std::process::Command::new("true")
        .spawn()
        .expect("spawn a child");
    let pid = child.id();
    child.wait().expect("reap the child");
    assert!(SystemLiveness.is_dead(pid, None));
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_live_pid_that_started_at_another_time_is_dead() {
    let pid = std::process::id();
    assert!(SystemLiveness.is_dead(pid, Some(own_start() - 5.0)));
    assert!(SystemLiveness.is_dead(pid, Some(own_start() + 1.0)));
}

#[test]
fn a_present_process_whose_start_cannot_be_read_is_alive() {
    assert!(!dead(&Unreadable, |_| true, 4242, Some(1.0)));
    assert!(!dead(&Unreadable, |_| true, 4242, None));
    assert!(dead(&Unreadable, |_| false, 4242, Some(1.0)));
    assert!(!SystemLiveness.is_dead(1, None));
}

#[cfg(unix)]
#[test]
fn pid_zero_is_alive_and_a_pid_past_the_signed_range_is_dead() {
    assert!(!SystemLiveness.is_dead(0, None));
    assert!(SystemLiveness.is_dead(i32::MAX as u32 + 1, None));
    assert!(SystemLiveness.is_dead(u32::MAX, None));
}
