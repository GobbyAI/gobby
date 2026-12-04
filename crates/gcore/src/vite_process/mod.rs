//! Starts and stops the web UI's Vite development server.
//!
//! The Rust side of `spawn_ui_server` and `stop_ui_server` in
//! `src/gobby/cli/utils_ui.py`. Both read and write `ui.pid` in the Gobby home, so each
//! side can stop a server the other started.
//!
//! Neither reads this process's own environment. The caller passes one in, and it
//! decides test protection, where `npm` is found and what the children inherit.

use std::collections::BTreeMap;
use std::ffi::OsString;

mod processes;
mod spawn;
mod stop;
#[cfg(any(windows, test))]
mod windows;

#[cfg(test)]
mod tests;

pub use processes::{Processes, SystemProcesses};
pub use spawn::{ProcessTree, SpawnRequest, StartGate, UiServer, spawn, spawn_with};
pub use stop::{StopRequest, stop, stop_with};

/// Environment variables by name. A caller with no reason to differ passes
/// `std::env::vars_os().collect()`.
pub type Environment = BTreeMap<OsString, OsString>;
