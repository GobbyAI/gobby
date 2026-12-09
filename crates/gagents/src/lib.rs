//! The agents crate: checkout routes, admission, and typed machine effects.

pub mod admission;
mod deletion;
pub mod effects;
pub mod family;
pub mod mcp;
pub mod recovery;
pub mod session_port;

pub use family::{CHECKOUTS, CheckoutsFamily};
