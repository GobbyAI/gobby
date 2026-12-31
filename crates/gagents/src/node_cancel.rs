//! What stopping a run on another machine needs from the daemon, as `cancel_remote_run` in
//! `src/gobby/hub/remote_cancel.py`. Dormant: no production caller yet.

use gobby_core::route_family::BoxFut;
use uuid::Uuid;

/// The signals a node accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeSignal {
    Term,
    Kill,
}

/// One `agent.cancel` command for the node that runs `run_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeStop {
    pub machine_id: Uuid,
    pub run_id: Uuid,
    pub terminal_id: Uuid,
    pub signal: NodeSignal,
    pub close_terminal: bool,
}

/// How the command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeAnswer {
    Stopped,
    StillRunning,
    /// The node replied with something other than a cancel result.
    Unreadable,
    /// The command failed with this code.
    Failed(String),
}

/// Sends a stop to a node and waits for its answer.
pub trait NodeCancel: Send + Sync {
    fn cancel(&self, stop: NodeStop) -> BoxFut<'_, NodeAnswer>;
}

/// The machines a call may reach.
#[derive(Clone, Copy)]
pub struct Reach<'a> {
    pub nodes: &'a dyn NodeCancel,
    pub user: CallerUser,
}

/// Whose machines the caller may reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerUser {
    /// The caller is bound to no user, so every machine is open to it.
    Unbound,
    /// The user must own the run's machine. A binding that names no user owns none.
    Bound(Option<Uuid>),
}
