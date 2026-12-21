//! Session delivery orchestration.

pub mod activation;
pub mod claim_hook;
pub mod cli_claim;
pub mod coordinator;
pub mod credential_settlement;
pub mod lookup;
pub mod managed;
pub mod preparation;
pub mod refs;
pub mod seat_search;
pub mod shared_host_claim;
pub mod startup_deferral;
pub mod terminal_context;
pub mod verified_identity;

/// Python's `LIVE_SESSION_STATUSES`.
pub const LIVE_SESSION_STATUSES: [&str; 8] = [
    "active",
    "paused",
    "waiting",
    "idle",
    "interrupted",
    "awaiting_input",
    "awaiting_approval",
    "awaiting_handoff",
];

#[cfg(test)]
mod test_support;
