//! The agents crate: the checkouts route family for `/api/source-control/worktrees` and
//! `/api/source-control/clones`, the one HTTP admission class its rows and the agents rows
//! declare, and the machine effects seam gdaemon implements.

pub mod admission;
pub mod effects;
pub mod family;
pub mod messaging;
pub mod turn;

pub use family::{CHECKOUTS, CheckoutsFamily};
