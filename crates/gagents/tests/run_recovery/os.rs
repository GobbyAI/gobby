//! The production process-group probe and uptime, on this machine. No database.

#[cfg(unix)]
use std::{
    os::unix::process::CommandExt,
    process::{Child, Command},
};

use gobby_agents::run_recovery::presence::{os_group, os_uptime};

use super::*;

/// A child in a process group of its own, killed and reaped when dropped, so a failing row leaves
/// nothing behind. Its process name is `sleep`.
#[cfg(unix)]
struct GroupLeader(Child);

#[cfg(unix)]
impl GroupLeader {
    fn spawn() -> Self {
        Self(
            Command::new("sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .expect("spawn a group leader"),
        )
    }

    fn pgid(&self) -> i32 {
        i32::try_from(self.0.id()).expect("pid fits")
    }

    fn reap(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
impl Drop for GroupLeader {
    fn drop(&mut self) {
        self.reap();
    }
}

#[cfg(unix)]
#[test]
fn r52_the_group_probe_reads_alive_then_dead_and_refuses_reserved_ids() {
    let mut leader = GroupLeader::spawn();
    let pgid = leader.pgid();
    assert_eq!(os_group(pgid), GroupState::Alive, "a running group");
    leader.reap();
    assert_eq!(os_group(pgid), GroupState::Dead, "a reaped group");
    for reserved in [0, 1, -1, -pgid] {
        assert_eq!(
            os_group(reserved),
            GroupState::Unknown,
            "group id {reserved}"
        );
    }
}

/// The host's own boot record, as seconds of uptime.
#[cfg(target_os = "macos")]
fn recorded_uptime() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};

    let output = Command::new("sysctl")
        .args(["-n", "kern.boottime"])
        .output()
        .expect("sysctl kern.boottime");
    let text = String::from_utf8(output.stdout).expect("utf-8");
    let seconds: f64 = text
        .split("sec = ")
        .nth(1)
        .and_then(|rest| rest.split(',').next())
        .and_then(|value| value.trim().parse().ok())
        .expect("boot seconds");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after the epoch");
    now.as_secs_f64() - seconds
}

#[cfg(target_os = "linux")]
fn recorded_uptime() -> f64 {
    std::fs::read_to_string("/proc/uptime")
        .expect("/proc/uptime")
        .split_whitespace()
        .next()
        .and_then(|value| value.parse().ok())
        .expect("uptime seconds")
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn r52_uptime_agrees_with_the_hosts_boot_record() {
    let uptime = os_uptime().expect("this machine's uptime");
    let recorded = recorded_uptime();
    let gap = (uptime.as_secs_f64() - recorded).abs();
    assert!(
        gap < 5.0,
        "uptime {uptime:?} against the boot record {recorded} s"
    );
}

#[cfg(not(unix))]
#[test]
fn unobservable_os_presence_is_unknown() {
    assert_eq!(os_group(7001), GroupState::Unknown);
    assert_eq!(os_uptime(), None);
}
