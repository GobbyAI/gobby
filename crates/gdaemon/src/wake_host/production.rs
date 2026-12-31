//! The production adapters a serve-built local wake reads through: the published write route,
//! the composer ledger snapshot, the transcript turn and the pane's foreground process.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, PoisonError, Weak};

use gobby_agents::host::ForegroundProcess;
use gobby_agents::messaging::wake::{LiveWakeDispatcher, WebChatWake};
use gobby_agents::watchdog_recovery::provider::SpawnedCapacityEpisode;
use gobby_core::family::ConfigEpoch;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::tail_cursor::{TurnObservation, TurnObserver, read_watchdog};
use gobby_sessions::transcripts::paths::TranscriptFolders;
use gobby_terminals::composer_ledger::{ComposerLedger, ComposerRead};
use gobby_terminals::leases::{FocusObserver, Registry};
use gobby_terminals::native_seat::{
    Foreground, SeatProbe, foreground_cli_check, inspect_foreground,
};
use gobby_terminals::repository::Terminal;
use gobby_terminals::write::verified_submit::{ComposerProbe, ComposerState};
use serde_json::Value;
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
    fn capture_launch_route(
        &self,
    ) -> Option<(
        Arc<gobby_terminals::write::Coordinator>,
        gobby_terminals::write_api::Fence,
    )> {
        let slot = self.slot.read().unwrap_or_else(PoisonError::into_inner);
        let route = slot.as_ref()?;
        Some((Arc::clone(route.coordinator()), route.capture_fence()?))
    }

    fn resolve(&self) -> Option<ResolvedRoute> {
        let route = self
            .slot
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        let coordinator = Arc::clone(route.coordinator());
        let leases = Arc::clone(coordinator.leases());
        let mut installed = self
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !installed
            .upgrade()
            .is_some_and(|current| Arc::ptr_eq(&current, &leases))
        {
            leases.set_focus_observer(Arc::clone(&self.observer));
            *installed = Arc::downgrade(&leases);
        }
        Some(ResolvedRoute {
            coordinator,
            leases,
        })
    }
}

/// Re-dispatches the wakes a focused pane withheld once its last viewer unfocuses. The release
/// runs on its own task, so a viewer's focus report never waits on a wake write.
pub fn focus_observer(
    host: Weak<NativeAttentionHost>,
    dispatcher: Arc<LiveWakeDispatcher>,
    web_chat: Arc<dyn WebChatWake>,
) -> FocusObserver {
    Arc::new(move |terminal: Uuid| {
        let (host, dispatcher, web_chat) =
            (host.clone(), Arc::clone(&dispatcher), Arc::clone(&web_chat));
        Box::pin(async move {
            let Some(host) = host.upgrade() else {
                return;
            };
            tokio::spawn(async move {
                host.release_focus(&dispatcher, &*web_chat, terminal).await;
            });
        })
    })
}

/// Reads the current composer proof from the shared host ledger.
pub struct LedgerProbe(pub Arc<Mutex<ComposerLedger>>);

impl LedgerProbe {
    pub(crate) async fn launch_prompt_ready(
        &self,
        launch: &crate::hub_launch::composition::LaunchIdentity,
        authenticated_start: Option<&crate::hub_launch::composition::LaunchIdentity>,
        terminal: &Terminal,
    ) -> bool {
        use gobby_terminals::repository::{Backend, Ownership, State};

        authenticated_start == Some(launch)
            && launch.terminal_id == Some(terminal.id)
            && terminal.session_id == Some(launch.child_session_id)
            && terminal.machine_id == launch.machine_id
            && terminal.project_id == launch.project_id
            && terminal.backend == Backend::Native
            && terminal.ownership == Ownership::Gobby
            && terminal.state == State::Live
            && self
                .0
                .lock()
                .await
                .read_for_delivery(&terminal.id.to_string())
                == ComposerRead::Empty
    }
}

impl ComposerProbe for LedgerProbe {
    /// An empty composer reads empty and daemon-held text reads as that draft; anything else,
    /// a gap or an operator draft included, fails closed.
    fn read<'a>(
        &'a self,
        terminal: &'a Terminal,
    ) -> futures_util::future::BoxFuture<'a, ComposerState> {
        Box::pin(async move {
            match self
                .0
                .lock()
                .await
                .read_for_delivery(&terminal.id.to_string())
            {
                ComposerRead::Empty => ComposerState::Empty,
                ComposerRead::Held {
                    text: Some(text), ..
                } => ComposerState::Draft(text),
                _ => ComposerState::Unreadable,
            }
        })
    }
}

/// The composer ledger snapshot under `home`, read once; a missing file reads as an empty
/// ledger, and an unreadable one as blocked.
pub fn load_ledger(home: &Path) -> ComposerLedger {
    ComposerLedger::load(&home.join("runtime/composer_ledger.json")).unwrap_or_else(|error| {
        tracing::warn!(target: super::TARGET, kind = ?error.kind(), "Composer snapshot could not be recovered");
        ComposerLedger::unreadable()
    })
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

    /// The session's source and transcript path, for a row of this hub's machine only.
    async fn transcript(&self, session: Uuid) -> Option<(String, Option<String>)> {
        if self.hub.is_nil() {
            return None;
        }
        let row = self
            .pool
            .get()
            .await
            .ok()?
            .query_opt(
                "SELECT source, transcript_path FROM sessions WHERE id = $1 AND machine_id = $2",
                &[&session, &self.hub],
            )
            .await
            .ok()??;
        Some((row.try_get(0).ok()?, row.try_get(1).ok()?))
    }
}

impl TurnProbe for TranscriptTurn {
    /// Python's `_transcript_turn_open`: a source that records no turn reads closed, and an
    /// unreadable or unconfined transcript reads unknown.
    fn turn_open(&self, session: Uuid) -> BoxFut<'_, Option<bool>> {
        Box::pin(async move {
            let (source, path) = self.transcript(session).await?;
            let folders = {
                let config = self.config.borrow();
                TranscriptFolders::new(&self.user_home, Some(&config))
            };
            tokio::task::spawn_blocking(move || {
                let path = path.as_deref().map(Path::new);
                match TurnObserver::open(&folders, &source, path, TurnObservation::Settled) {
                    Ok(None) => Some(false),
                    Ok(Some(mut observer)) => observer.observe().map(|settled| !settled),
                    Err(_) => None,
                }
            })
            .await
            .ok()?
        })
    }

    fn capacity_current<'a>(
        &'a self,
        session: Uuid,
        episode: &'a SpawnedCapacityEpisode<'_>,
    ) -> BoxFut<'a, bool> {
        Box::pin(async move {
            let Some((source, Some(path))) = self.transcript(session).await else {
                return false;
            };
            let path = Path::new(&path);
            if source != "codex" || path != episode.transcript {
                return false;
            }
            let folders = {
                let config = self.config.borrow();
                TranscriptFolders::new(&self.user_home, Some(&config))
            };
            read_watchdog(&folders, &source, path)
                .await
                .is_some_and(|snapshot| episode.matches(&snapshot))
        })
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

    /// The source and recorded terminal context of the pane's session, on the pane's machine.
    async fn seat(&self, terminal: &Terminal) -> Option<(String, Value)> {
        let session = terminal.session_id?;
        let row = self
            .pool
            .get()
            .await
            .ok()?
            .query_opt(
                "SELECT source, terminal_context FROM sessions WHERE id = $1 AND machine_id = $2",
                &[&session, &terminal.machine_id],
            )
            .await
            .ok()??;
        Some((
            row.try_get(0).ok()?,
            row.try_get::<_, Option<Value>>(1).ok()??,
        ))
    }
}

impl PaneForeground for SeatForeground {
    /// The session's recorded CLI owns the pane's foreground and carries the session's source
    /// name. Unlike Python's `_foreground_agent_cli`, a bare shell is not told apart: every
    /// other answer is unconfirmed.
    fn foreground<'a>(&'a self, terminal: &'a Terminal) -> BoxFut<'a, ForegroundProcess> {
        Box::pin(async move {
            let Some((source, context)) = self.seat(terminal).await else {
                return ForegroundProcess::Unconfirmed;
            };
            let probe = Arc::clone(&self.probe);
            tokio::task::spawn_blocking(move || {
                let Some(context) = context.as_object() else {
                    return ForegroundProcess::Unconfirmed;
                };
                let Foreground::Owned { pid, .. } = inspect_foreground(&*probe, context) else {
                    return ForegroundProcess::Unconfirmed;
                };
                match foreground_cli_check(&*probe, pid, &source) {
                    Ok(()) => ForegroundProcess::AgentCli,
                    Err(_) => ForegroundProcess::Unconfirmed,
                }
            })
            .await
            .unwrap_or(ForegroundProcess::Unconfirmed)
        })
    }
}
