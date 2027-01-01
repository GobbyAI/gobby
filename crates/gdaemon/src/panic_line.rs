//! The daemon's panic hook: where a panic happened, never what it said.

use std::fs::File;
use std::io::Write;
use std::panic;

/// Replaces the default hook, whose line holds the panic's message. The line goes to standard
/// error past its lock, which the panicking thread or another one may hold, and needs no logging.
pub fn install() {
    panic::set_hook(Box::new(|info| {
        let line = match info.location() {
            Some(place) => format!("gdaemon: panic at {place}\n"),
            None => "gdaemon: panic at an unknown place\n".to_owned(),
        };
        if let Some(mut stderr) = standard_error() {
            // Nobody is left to tell when standard error is gone.
            drop(stderr.write_all(line.as_bytes()));
        }
    }));
}

/// A handle of its own on standard error.
#[cfg(unix)]
fn standard_error() -> Option<File> {
    use std::os::fd::AsFd;
    let stderr = std::io::stderr().as_fd().try_clone_to_owned();
    stderr.ok().map(File::from)
}

#[cfg(windows)]
fn standard_error() -> Option<File> {
    use std::os::windows::io::AsHandle;
    let stderr = std::io::stderr().as_handle().try_clone_to_owned();
    stderr.ok().map(File::from)
}
