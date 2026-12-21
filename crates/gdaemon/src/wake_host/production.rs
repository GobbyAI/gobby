//! The production adapters a serve-built local wake reads through: the published write route,
//! the composer ledger snapshot, the transcript turn and the pane's foreground process.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, Weak};

use gobby_agents::host::ForegroundProcess;
use gobby_agents::messaging::wake::{LiveWakeDispatcher, WebChatWake};
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_terminals::composer_ledger::ComposerLedger;
use gobby_terminals::leases::{FocusObserver, Registry};
use gobby_terminals::native_seat::SeatProbe;
use gobby_terminals::repository::Terminal;
use gobby_terminals::write::verified_submit::{ComposerProbe, ComposerState};
use tokio::sync::{Mutex, watch};
use uuid::Uuid;

use super::NativeAttentionHost;
use super::terminal::{PaneForeground, ResolvedRoute, TerminalRoute, TurnProbe};
use crate::state::TerminalRouteSlot;

#[cfg(test)]
#[path = "production/tests.rs"]
mod tests;

/// The write route serve publishes while the native runtime runs. Each newly published
/// registry gets the focus observer, so a restart's registry reports focus loss too.
pub struct SlotRoute {
    slot: TerminalRouteSlot,
    observer: FocusObserver,
    installed: StdMutex<Weak<Registry>>,
}

impl SlotRoute {
    pub fn new(slot: TerminalRouteSlot, observer: FocusObserver) -> Self {
        Self {
            slot,
            observer,
            installed: StdMutex::new(Weak::new()),
        }
    }
}

impl TerminalRoute for SlotRoute {
    fn resolve(&self) -> Option<ResolvedRoute> {
        // RED stub: never resolves.
        let _ = (&self.slot, &self.observer, &self.installed);
        None
    }
}

/// Re-dispatches the wakes a focused pane withheld once its last viewer unfocuses.
pub fn focus_observer(
    host: Weak<NativeAttentionHost>,
    dispatcher: Arc<LiveWakeDispatcher>,
    web_chat: Arc<dyn WebChatWake>,
) -> FocusObserver {
    // RED stub: releases nothing.
    let _ = (host, dispatcher, web_chat);
    Arc::new(|_terminal: Uuid| Box::pin(async {}))
}

/// Reads the composer from the ledger snapshot. The daemon never saves it.
pub struct LedgerProbe(pub Arc<Mutex<ComposerLedger>>);

impl ComposerProbe for LedgerProbe {
    fn read<'a>(
        &'a self,
        terminal: &'a Terminal,
    ) -> futures_util::future::BoxFuture<'a, ComposerState> {
        // RED stub: always unreadable.
        let _ = (&self.0, terminal);
        Box::pin(async { ComposerState::Unreadable })
    }
}

/// The composer ledger snapshot under `home`, read once; a missing or unreadable file reads
/// as an empty ledger awaiting its subscription.
pub fn load_ledger(home: &Path) -> ComposerLedger {
    // RED stub: always empty.
    let _ = home;
    ComposerLedger::default()
}

/// Reads a session's transcript for a turn in flight: only a row of this hub's machine, and
/// only inside its source's transcript folder.
pub struct TranscriptTurn {
    pool: Arc<Pool>,
    hub: Uuid,
    user_home: PathBuf,
    config: watch::Receiver<ConfigEpoch>,
}

impl TranscriptTurn {
    pub fn new(
        pool: Arc<Pool>,
        hub: Uuid,
        user_home: PathBuf,
        config: watch::Receiver<ConfigEpoch>,
    ) -> Self {
        Self {
            pool,
            hub,
            user_home,
            config,
        }
    }
}

impl TurnProbe for TranscriptTurn {
    fn turn_open(&self, session: Uuid) -> BoxFut<'_, Option<bool>> {
        // RED stub: never readable.
        let _ = (&self.pool, self.hub, &self.user_home, &self.config, session);
        Box::pin(async { None })
    }
}

/// Confirms an agent CLI in the pane's foreground from its session's terminal context.
pub struct SeatForeground {
    pool: Arc<Pool>,
    probe: Arc<dyn SeatProbe>,
}

impl SeatForeground {
    pub fn new(pool: Arc<Pool>, probe: Arc<dyn SeatProbe>) -> Self {
        Self { pool, probe }
    }
}

impl PaneForeground for SeatForeground {
    fn foreground<'a>(&'a self, terminal: &'a Terminal) -> BoxFut<'a, ForegroundProcess> {
        // RED stub: never confirms.
        let _ = (&self.pool, &self.probe, terminal);
        Box::pin(async { ForegroundProcess::Unconfirmed })
    }
}
