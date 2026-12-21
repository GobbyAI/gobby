//! Local terminal wakes: the one verified-submit lease a wake holds on its bound pane, the
//! composer and turn reads under it, focus holds, and the guarded write.

use std::sync::Arc;

use gobby_agents::attention::AttentionStore;
use gobby_agents::host::ForegroundProcess;
use gobby_core::route_family::BoxFut;
use gobby_terminals::composer_ledger::ComposerLedger;
use gobby_terminals::leases::Registry;
use gobby_terminals::repository::Terminal;
use gobby_terminals::write::Coordinator;
use gobby_terminals::write::verified_submit::ComposerProbe;
use tokio::sync::Mutex;
use uuid::Uuid;

#[cfg(test)]
#[path = "terminal/tests.rs"]
mod tests;

/// Whether a session's transcript shows a turn in flight. `None` when it cannot be read.
pub trait TurnProbe: Send + Sync {
    fn turn_open(&self, session: Uuid) -> BoxFut<'_, Option<bool>>;
}

/// What runs in a pane's foreground. A read failure answers unconfirmed.
pub trait PaneForeground: Send + Sync {
    fn foreground<'a>(&'a self, terminal: &'a Terminal) -> BoxFut<'a, ForegroundProcess>;
}

/// The terminal services a local wake writes through. Serve passes none until the daemon owns
/// a composer ledger, a composer probe, a turn observer and a pane foreground probe; until
/// then a local terminal wake answers `send_keys_target_unconfirmed`.
pub struct TerminalHandles {
    pub coordinator: Arc<Coordinator>,
    /// The registry `coordinator` was built with: focus and viewers.
    pub leases: Arc<Registry>,
    pub ledger: Arc<Mutex<ComposerLedger>>,
    pub probe: Arc<dyn ComposerProbe>,
    pub turn: Arc<dyn TurnProbe>,
    pub foreground: Arc<dyn PaneForeground>,
    pub attention: Arc<AttentionStore>,
}
