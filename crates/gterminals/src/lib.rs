//! Terminal route family: daemon-side clients for the gterm host wire.
//!
//! The gterm host stays the PTY owner. This crate speaks its two existing
//! sockets unchanged: newline-delimited JSON control ([`control`]) and
//! length-prefixed bincode frames ([`frames`]). The wire contract, not the
//! gterm implementation, is the seam: the frame types here mirror gterm's and
//! are pinned to its golden corpus by `tests/protocol_contract.rs`.
//!
//! [`ws_protocol`] is the backend-neutral terminal WS codec that browsers and
//! gclient speak, pinned to the shared terminal WS corpus by
//! `tests/ws_golden.rs`.
//!
//! `RouteFamily` is defined in gcore (`gobby_core::route_family`); this crate
//! exports the family identity as constants for gdaemon's routing table to use.

pub mod composer_ledger;
pub mod control;
#[cfg(unix)]
pub use gobby_terminal::direct_pane_refs;
pub mod family;
pub mod frames;
pub mod hold;
pub mod host;
pub mod inventory;
pub mod leases;
pub mod local_spawn;
pub mod native_seat;
pub mod native_write;
pub mod reconcile;
pub mod repository;
pub mod session_links;
pub mod settler;
pub mod turn_observer;
mod workspace;
pub mod write;
pub mod write_api;
pub mod ws;
pub mod ws_protocol;

pub use workspace::mcp::{WorkspaceMcp, WorkspaceMcpActor, WorkspaceMcpScope};
pub use workspace::occupancy::{OWNER_PROBE_BOUND, SpawnOwners, Uncertain};
pub use workspace::operations::{
    WorkspaceChange, WorkspaceClosing, WorkspaceOutcome, WorkspaceReply,
};
pub use workspace::pane_io as workspace_pane_io;
pub use workspace::pane_labels::clear_pane_label;
pub use workspace::placement as workspace_placement;
pub use workspace::read_store::{WorkspaceReadStore, WorkspaceRows};
pub use workspace::read_sweep::WorkspaceReadSweeper;
pub use workspace::read_ws::{
    WorkspaceEventScope, WorkspaceRead, WorkspaceReadPorts, WorkspaceReadSelection,
    WorkspaceReadSnapshot, WorkspaceSubscription,
};
pub use workspace::ws::{WorkspaceOpError, WorkspaceOpService, WorkspaceOperation, WorkspaceOps};

/// The family key in bootstrap `front_door.routes`.
pub const FAMILY_NAME: &str = "terminal_ws";

/// Path prefixes the terminal family claims, matched on whole segments.
pub const ROUTE_PREFIXES: &[&str] = &["/api/terminals"];
