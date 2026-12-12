//! The agents crate: the checkouts route family for `/api/source-control/worktrees` and
//! `/api/source-control/clones`, the one HTTP admission class its rows and the agents rows
//! declare, and the machine effects seam gdaemon implements. The agents family and the
//! agent run domain are declared dormant. Definition activation and persona changes are
//! computed by dormant pure functions, with a dormant transaction seam for activation.

pub mod activation;
pub mod admission;
pub mod definitions;
pub mod effects;
pub mod family;
pub mod personas;
pub mod runs;
pub mod workspaces;

pub use family::{AGENTS, AgentsFamily, CHECKOUTS, CheckoutsFamily};
