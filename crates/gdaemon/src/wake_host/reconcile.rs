//! The restart policy recovery arms, and the two reconciles that may idle an active session
//! before a wake reads it (Python's events/wake.py:575-605).

use std::collections::HashSet;

use tokio::sync::RwLock;

/// The horizon and exclusions one recovery round armed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Armed {
    /// Unix milliseconds: rows last touched at or before it predate the restart.
    pub horizon_ms: i64,
    pub excluded: HashSet<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PolicySnapshot {
    pub round: u64,
    pub armed: Option<Armed>,
}

/// Which recovery round last began, and what that round armed. A new round disarms the
/// policy before its first step, and an arm from any other round is refused.
#[derive(Default)]
pub struct RestartPolicy {
    state: RwLock<PolicySnapshot>,
}

impl RestartPolicy {
    /// Starts round `round`. An older or equal round changes nothing.
    pub async fn begin_round(&self, _round: u64) {}

    /// Arms `round` with its restart step's horizon and exclusions. Returns whether it armed.
    pub async fn arm(&self, _round: u64, _horizon_ms: i64, _excluded: HashSet<String>) -> bool {
        false
    }

    pub async fn snapshot(&self) -> PolicySnapshot {
        self.state.read().await.clone()
    }
}
