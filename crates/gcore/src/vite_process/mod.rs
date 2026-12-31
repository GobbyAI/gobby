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

mod install;
#[cfg(windows)]
mod job;
mod pid_file;
mod port;
mod processes;
mod spawn;
mod stop;
mod tree;
mod ui_log;
#[cfg(any(windows, test))]
mod windows;

#[cfg(test)]
mod tests;

pub use install::{InstallPlan, install_plan};
pub use pid_file::{remove as remove_pid_file, running_pid};
pub use processes::{CleanupGate, Processes, SystemProcesses};
pub use spawn::{SpawnRequest, StartGate, UiServer, ViteLogOpen, npm_program, spawn, spawn_with};
pub use stop::{StopRequest, stop, stop_with};
pub use tree::ProcessTree;

/// Environment variables by name. A caller with no reason to differ passes
/// `std::env::vars_os().collect()`.
pub type Environment = BTreeMap<OsString, OsString>;
