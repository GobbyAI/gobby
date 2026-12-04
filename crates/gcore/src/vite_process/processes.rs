//! What a start or a stop asks of processes it did not start itself.

use std::io;
use std::path::PathBuf;
use std::time::Duration;

/// Reads, signals and waits on other processes.
///
/// Every decision about which pid to signal is made above this trait, so a test can
/// record the signals instead of sending them.
pub trait Processes: Send + Sync {
    /// Whether `pid` is running. A zombie is not.
    fn is_alive(&self, pid: u32) -> bool;
    /// When `pid` started, in seconds since the Unix epoch.
    fn start_time(&self, pid: u32) -> Option<f64>;
    fn cmdline(&self, pid: u32) -> Option<Vec<String>>;
    fn cwd(&self, pid: u32) -> Option<PathBuf>;
    /// Every descendant of `pid`, or `None` when `pid` itself cannot be read.
    fn children_recursive(&self, pid: u32) -> Option<Vec<u32>>;
    /// The pids with a TCP socket listening on `port`, on any address. A process whose
    /// sockets cannot be read is left out.
    fn listening_on(&self, port: u16) -> Vec<u32>;
    /// Ask `pid` to exit. The error kind is `NotFound` when no such process exists.
    fn terminate(&self, pid: u32) -> io::Result<()>;
    /// End `pid` at once. The error kind is `NotFound` when no such process exists.
    fn kill(&self, pid: u32) -> io::Result<()>;
    /// Block this thread for `duration`.
    fn sleep(&self, duration: Duration);
}

/// The operating system's processes.
#[derive(Clone, Copy, Debug)]
pub struct SystemProcesses;

impl Processes for SystemProcesses {
    fn is_alive(&self, _pid: u32) -> bool {
        false
    }

    fn start_time(&self, _pid: u32) -> Option<f64> {
        None
    }

    fn cmdline(&self, _pid: u32) -> Option<Vec<String>> {
        None
    }

    fn cwd(&self, _pid: u32) -> Option<PathBuf> {
        None
    }

    fn children_recursive(&self, _pid: u32) -> Option<Vec<u32>> {
        None
    }

    fn listening_on(&self, _port: u16) -> Vec<u32> {
        Vec::new()
    }

    fn terminate(&self, _pid: u32) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn kill(&self, _pid: u32) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn sleep(&self, _duration: Duration) {}
}
