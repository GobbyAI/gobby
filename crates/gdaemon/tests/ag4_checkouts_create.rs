//! Native worktree create (`gobby-worktrees:create_worktree` and
//! `POST /api/source-control/worktrees`) against real Git in a temporary root.
//!
//! Every fixture rebuilds the recorder's create world: the source checkout at
//! `<case>/checkout` on branch `caller`, a local bare `origin`, a temporary Gobby home
//! whose managed root is `<case>/gobby/worktrees`, this machine's `project_checkouts` row
//! and an isolated hub. A recording `CreateEffects` stands in for the isolation marker and
//! the code-index pin; no test touches the network or the real `~/.gobby`.
//!
//! - `replay`: the recorded MCP and HTTP rows, with Git and row deltas.
//! - `precedence`: the order of Python's refusals, and fetch failure redaction.
//! - `rollback`: a late failure removes only what the call created.
//! - `gates`: unavailable before any effect, the frozen-workspace refusals, machine
//!   ownership, the HTTP route claim and its ref validation.
//! - `paths`: the managed root, supplied and default checkout paths.
//! - `callers`: each verified MCP caller class, and the fork source on this machine.
//! - `guards`: confined browsers, and which explicit `project_path` a create accepts.
//! - `marker`, `cargo`, `pin`: the production `CreateEffects` in place of the recording one,
//!   with a stand-in `gcode`.
//! - `mount`: both checkout servers in the production gateway registry.

#[path = "ag4_checkouts_create/world.rs"]
mod world;

#[path = "ag4_checkouts_create/replay.rs"]
mod replay;

#[cfg(unix)]
#[path = "ag4_checkouts_create/clones.rs"]
mod clones;

#[path = "ag4_checkouts_create/precedence.rs"]
mod precedence;

#[path = "ag4_checkouts_create/rollback.rs"]
mod rollback;

#[path = "ag4_checkouts_create/gates.rs"]
mod gates;

#[path = "ag4_checkouts_create/paths.rs"]
mod paths;

#[path = "ag4_checkouts_create/callers.rs"]
mod callers;

#[cfg(unix)]
#[path = "ag4_checkouts_create/guards.rs"]
mod guards;

#[cfg(unix)]
#[path = "ag4_checkouts_create/native.rs"]
mod native;

#[cfg(unix)]
#[path = "ag4_checkouts_create/mount.rs"]
mod mount;

#[cfg(unix)]
#[path = "ag4_checkouts_create/marker.rs"]
mod marker;

#[cfg(unix)]
#[path = "ag4_checkouts_create/cargo.rs"]
mod cargo;

#[cfg(unix)]
#[path = "ag4_checkouts_create/pin.rs"]
mod pin;
