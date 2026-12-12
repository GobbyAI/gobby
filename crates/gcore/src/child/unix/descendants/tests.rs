use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use super::{Tracked, start_time};

/// A `sleep` child, killed and reaped on drop whatever the test reached.
struct Sleeper(Child);

impl Sleeper {
    fn start(own_group: bool) -> Self {
        let mut command = Command::new("sleep");
        command.arg("30");
        if own_group {
            command.process_group(0);
        }
        Self(command.spawn().expect("sleep starts"))
    }

    fn pid(&self) -> i32 {
        i32::try_from(self.0.id()).expect("pid fits")
    }

    /// Whether the child is still running, reaping it if it has exited.
    fn running(&mut self) -> bool {
        matches!(self.0.try_wait(), Ok(None))
    }

    fn exits_within(&mut self, limit: Duration) -> bool {
        let started = Instant::now();
        while started.elapsed() < limit {
            if !self.running() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn reused_identity_is_never_signalled() {
    let mut provider = Sleeper::start(true);
    let mut current = Sleeper::start(false);
    let mut reused = Sleeper::start(false);
    let current_start = start_time(current.pid()).expect("start time of a live child");
    let reused_start = start_time(reused.pid()).expect("start time of a live child");
    let tracked = [
        Tracked {
            pid: current.pid(),
            start: current_start,
        },
        // The PID now names a process that started at another time: a reused identity.
        Tracked {
            pid: reused.pid(),
            start: reused_start.wrapping_add(1),
        },
    ];

    super::super::signal_tree(provider.pid(), &tracked, libc::SIGTERM);

    assert!(
        provider.exits_within(Duration::from_secs(5)),
        "the provider's group was not signalled"
    );
    assert!(
        current.exits_within(Duration::from_secs(5)),
        "a tracked descendant with its recorded start time was not signalled"
    );
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        reused.running(),
        "a PID whose start time no longer matches was signalled"
    );
}
