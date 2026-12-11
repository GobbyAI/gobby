//! Freeing the port of a web UI server that a start found running
//! (`src/gobby/cli/utils_ui.py:156-199`).

use std::io;
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::time::Duration;

use super::Processes;
use super::processes::{Found, is_ui_server};

/// The holder and its descendants have 3 s to exit (`src/gobby/cli/utils_ui.py:190`), with
/// psutil 6.1.1's longest wait between two looks (`psutil/_psposix.py`, `wait_pid`).
const EXIT_POLL: Duration = Duration::from_millis(40);
const EXIT_POLLS: u32 = 75;
/// The port has 5.0 s to become free (`src/gobby/cli/utils_ui.py:282`), with a look every
/// 0.1 s (`src/gobby/cli/utils_process.py:122-125`).
const PORT_POLL: Duration = Duration::from_millis(100);
const PORT_POLLS: u32 = 50;

/// `is_port_available(port, host="0.0.0.0")` (`src/gobby/cli/utils_process.py:73-85`).
pub(super) fn is_available(port: u16) -> bool {
    TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).is_ok()
}

/// `_find_gobby_ui_port_holder`: the process that listens on `port` and reads as a web UI
/// server in `web_dir`.
pub(super) fn find_holder(processes: &dyn Processes, port: u16, web_dir: &Path) -> Option<Found> {
    processes
        .listening_on(port)
        .into_iter()
        // Its start time is read first, so a process that gets its pid later is not it.
        .map(|pid| Found::new(processes, pid))
        .find(|holder| is_ui_server(processes, holder.pid, Some(web_dir)))
}

/// `_terminate_ui_process` and `wait_for_port_available`: end `holder`, and return whether
/// `port` is free then.
pub(super) fn free(processes: &dyn Processes, port: u16, holder: Found) -> bool {
    end(processes, holder);
    for _ in 0..PORT_POLLS {
        if is_available(port) {
            return true;
        }
        processes.sleep(PORT_POLL);
    }
    false
}

fn end(processes: &dyn Processes, holder: Found) {
    let mut left = Found::descendants(processes, holder.pid).unwrap_or_default();
    left.insert(0, holder);
    if !holder.is_running(processes) {
        return;
    }
    if let Err(error) = processes.terminate(holder.pid)
        && error.kind() == io::ErrorKind::NotFound
    {
        return;
    }
    for _ in 0..EXIT_POLLS {
        left.retain(|process| process.is_running(processes));
        if left.is_empty() {
            return;
        }
        processes.sleep(EXIT_POLL);
    }
    for process in left {
        if process.is_running(processes) {
            // It may have exited since, or belong to another user.
            let _ = processes.kill(process.pid);
        }
    }
}
