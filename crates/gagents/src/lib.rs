//! The agents crate: the checkouts route family for `/api/source-control/worktrees` and
//! `/api/source-control/clones`, the one HTTP admission class its rows and the agents rows
//! declare, and the machine effects seam gdaemon implements. The agents family and the
//! agent run domain are declared dormant.

pub mod admission;
pub mod blocked_run;
pub mod capture;
pub mod checkout_reads;
pub mod completion_wait;
pub mod effects;
pub mod family;
pub mod messaging;
pub mod parked;
pub mod retry;
pub mod run_outcome;
pub mod run_reads;
pub mod run_store;
pub mod runs;
pub mod structured_end;
pub mod stuck;
pub mod termination;
pub mod turn;

pub use family::{AGENTS, AgentsFamily, CHECKOUTS, CheckoutsFamily};
