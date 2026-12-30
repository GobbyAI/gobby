//! `gdaemon stop-signal`: stops a daemon whose shutdown route answers 503.
//!
//! One fixed connection carries the whole attempt. The process that is signalled is the one
//! that owns the server side of that connection and holds the singleton.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use gobby_core::pid_file::{CheckedDaemonIdentity, ProcessPresence};
use serde::Serialize;

use crate::admin_lifecycle::ports::HandoffGuardPort;
use crate::front_door::peer_identity::ProcessTable;

/// The daemon to stop, and what its shutdown route is asked.
pub(crate) struct Request<'a> {
    pub address: SocketAddr,
    pub credential: &'a str,
    pub pid_file: &'a Path,
    pub machine: &'a str,
    pub identity: &'a CheckedDaemonIdentity,
    pub force: bool,
}

/// What the attempt reads and acts on outside its connection.
pub(crate) struct Ports<'a> {
    pub table: &'a dyn ProcessTable,
    pub guard: &'a dyn HandoffGuardPort,
    pub process: &'a dyn TargetProcess,
    /// How long the signalled process may take to exit.
    pub exit_limit: Duration,
}

pub(crate) trait TargetProcess: Send + Sync {
    /// Sends SIGTERM, or SIGKILL with `kill`, only if `verify` holds immediately before.
    fn signal(&self, pid: u32, kill: bool, verify: &dyn Fn() -> bool) -> bool;
    fn presence(&self, identity: &CheckedDaemonIdentity) -> ProcessPresence;
}

/// The one line that the caller reads.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum Outcome {
    /// The route took the stop. Nothing was signalled.
    ShuttingDown,
    StopInProgress,
    HandoffPending,
    IdentityChanged,
    /// The process exited after SIGTERM.
    Signalled,
    /// The process exited after SIGKILL.
    Killed,
    /// A signal was sent and the exit is unconfirmed.
    Incomplete,
    /// Nothing was signalled, for this reason.
    Refused {
        reason: &'static str,
    },
}

pub(crate) async fn stop(_request: &Request<'_>, _ports: &Ports<'_>) -> Outcome {
    Outcome::Refused {
        reason: "not_ported",
    }
}

#[cfg(test)]
#[path = "stop_signal/tests.rs"]
mod tests;
