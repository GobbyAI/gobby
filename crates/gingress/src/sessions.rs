//! Session delivery orchestration.

pub mod activation;
pub mod claim_hook;
pub mod cli_claim;
pub mod coordinator;
pub mod lookup;
pub mod managed;
pub mod preparation;
pub mod refs;
pub mod startup_deferral;
pub mod terminal_context;

#[cfg(test)]
mod test_support;
