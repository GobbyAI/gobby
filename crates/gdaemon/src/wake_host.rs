//! The daemon's native attention host for `LiveWakeDispatcher`: wake state from the hub rows,
//! the wake record, node composer reports and the web chat answer.
//! Dormant: serve builds it once, and no lane dispatches through it until activation.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, PoisonError};

use chrono::{DateTime, Utc};
use gobby_agents::attention::AttentionState;
use gobby_agents::host::{
    AttentionHost, NodeComposer, ResponseTargetError, ResponseTerminal, WakeEffect, WakeState,
    WakeTerminal,
};
use gobby_agents::messaging::wake::{
    LiveWake, LiveWakeDispatcher, WAKE_PROMPT, WakeRequest, WebChatWake,
};
use gobby_agents::runs::restart::RunCursor;
use gobby_core::admission::Caller;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use tokio::sync::Mutex;
use uuid::Uuid;

mod node;
mod production;
mod reconcile;
mod record;
mod recovery_steps;
pub(crate) mod replay;
mod response;
pub(crate) mod settle;
mod state;
pub(crate) use state::LIVE_SPAWNED_TERMINAL;
mod subscription;
mod terminal;
mod web_chat;

pub use production::{
    LedgerProbe, SeatForeground, SlotRoute, TranscriptTurn, focus_observer, load_ledger,
};
pub use reconcile::{Armed, PolicySnapshot, RestartPolicy};
pub(crate) use recovery_steps::{
    barrier_ids, install_restart_reconciliation, restart_reconciliation_cut,
};
pub(crate) use subscription::{ComposerFeed, NativeComposerLedger};
use terminal::PaneIdentity;
pub(crate) use terminal::retire_wake_submission_in;
pub use terminal::{PaneForeground, ResolvedRoute, TerminalHandles, TerminalRoute, TurnProbe};
pub use web_chat::{FencedWebChatWake, NativeWebChatWake};

const TARGET: &str = "gobby.wake";

#[cfg(test)]
#[path = "wake_host/tests.rs"]
mod tests;

/// Answers the dispatcher's reads and effects from the serve pool. One per daemon.
pub struct NativeAttentionHost {
    pool: Arc<Pool>,
    /// This daemon's machine id: a terminal on another machine routes as a node terminal.
    machine_id: Uuid,
    /// None until serve owns the local terminal services.
    terminal: Option<TerminalHandles>,
    restart: RestartPolicy,
    restart_run_cursor: Mutex<Option<(FenceCapture, RunCursor)>>,
    /// The sessions whose agent run the last complete barrier left unresolved.
    turn_end_held: std::sync::Mutex<HashSet<String>>,
    /// Carries the status effects of a reconcile that idles a session.
    sink: StatusSink,
    /// The sessions whose wake a focused pane withheld, by terminal.
    /// Each withheld session keeps the identity of the pane it was withheld from.
    focus_holds: Mutex<HashMap<Uuid, HashMap<Uuid, PaneIdentity>>>,
    launch_receipts: terminal::launch::LaunchReceipts,
    /// Settles the terminals of dead hosts, bound only while this daemon owns a terminal host.
    orphans: std::sync::Mutex<Option<OrphanSweep>>,
}

pub(crate) type OrphanSweep = Arc<dyn Fn() -> BoxFut<'static, anyhow::Result<()>> + Send + Sync>;

pub(crate) use terminal::launch::{
    Delivery as LaunchPromptDelivery, LaunchProof, LaunchRegistration, PROMPT_WINDOW,
};

impl NativeAttentionHost {
    pub(crate) fn terminal_handles(&self) -> Option<&TerminalHandles> {
        self.terminal.as_ref()
    }

    /// `sink` carries the status effects of a reconcile that idles a session.
    pub fn new(
        pool: Arc<Pool>,
        machine_id: Uuid,
        terminal: Option<TerminalHandles>,
        sink: StatusSink,
    ) -> Self {
        Self {
            pool,
            machine_id,
            terminal,
            restart: RestartPolicy::default(),
            restart_run_cursor: Mutex::default(),
            turn_end_held: std::sync::Mutex::default(),
            sink,
            focus_holds: Mutex::default(),
            launch_receipts: terminal::launch::LaunchReceipts::default(),
            orphans: std::sync::Mutex::default(),
        }
    }

    pub(crate) fn bind_orphan_sweep(&self, sweep: Option<OrphanSweep>) {
        *self.orphans.lock().unwrap_or_else(PoisonError::into_inner) = sweep;
    }

    /// Settles the terminals of dead hosts. Does nothing without an owned terminal host.
    pub(crate) async fn settle_orphans(&self) -> anyhow::Result<()> {
        let sweep = self
            .orphans
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match sweep {
            Some(sweep) => sweep().await,
            None => Ok(()),
        }
    }

    /// Recovery arms this after a safe restart step and disarms it when a round begins.
    pub fn restart_policy(&self) -> &RestartPolicy {
        &self.restart
    }

    /// Replaces the sessions whose agent run is unresolved. Recovery sets them after each
    /// complete barrier.
    pub(crate) fn hold_turn_end_idle(&self, sessions: HashSet<String>) {
        *self
            .turn_end_held
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = sessions;
    }

    /// Whether the idle-prompt reconcile must leave `session` active.
    pub(crate) fn turn_end_idle_held(&self, session: Uuid) -> bool {
        self.turn_end_held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&session.to_string())
    }

    /// A viewer stopped focusing `terminal`: re-dispatches each wake that focus withheld
    /// there, only to that terminal and only while its mailbox is unread (Python's
    /// `release_focus_hold`, wake.py:235-245). The holds are taken before any dispatch, so a
    /// re-dispatch that is withheld again registers anew. Each re-dispatch writes only while
    /// the locked pane is still the one its wake was withheld from. A wake that a lost lease
    /// kept from being delivered stays held.
    pub async fn release_focus(
        &self,
        dispatcher: &LiveWakeDispatcher,
        web_chat: &dyn WebChatWake,
        terminal: Uuid,
    ) {
        if self.pool.authority_lost() {
            return;
        }
        let sessions = self
            .focus_holds
            .lock()
            .await
            .remove(&terminal)
            .unwrap_or_default();
        let expected = terminal.to_string();
        for (session, pane) in sessions {
            let request = WakeRequest {
                session,
                prompt: WAKE_PROMPT,
                require_unread: true,
                bypass_debounce: false,
                expected_terminal: None,
            };
            let answer = dispatcher
                .replay(self, web_chat, request, &expected, &pane)
                .await;
            if !matches!(answer, Ok(LiveWake::Delivered(_))) && self.pool.authority_lost() {
                let mut holds = self.focus_holds.lock().await;
                let held = holds.entry(terminal).or_default();
                held.entry(session).or_insert(pane);
            }
            match answer {
                Ok(answer) => {
                    tracing::debug!(target: TARGET, %session, %terminal, ?answer, "focus release wake");
                }
                Err(error) => {
                    tracing::warn!(target: TARGET, %session, %terminal, %error, "focus release wake failed");
                }
            }
        }
    }
}

impl AttentionHost for NativeAttentionHost {
    fn response_terminal<'a>(
        &'a self,
        entry: &'a AttentionState,
        caller: &'a Caller,
    ) -> BoxFut<'a, Result<Box<dyn ResponseTerminal + 'a>, ResponseTargetError>> {
        Box::pin(response::response_terminal(self, entry, caller))
    }

    /// Reconciles an active row first: a session the restart left active, or one whose turn
    /// settled at an empty prompt, may be idled before the wake decides.
    fn wake_state(&self, session: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        Box::pin(async move {
            let state = state::wake_state(&self.pool, self.machine_id, session).await?;
            if state.as_ref().is_some_and(|state| state.status == "active") {
                let outcome = self.reconcile(session).await;
                tracing::debug!(target: TARGET, %session, outcome, "wake reconcile");
                if outcome == "idle" {
                    return state::wake_state(&self.pool, self.machine_id, session).await;
                }
            }
            Ok(state)
        })
    }

    fn read_state(&self, session: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        Box::pin(state::wake_state(&self.pool, self.machine_id, session))
    }

    /// Without terminal services no terminal is locked.
    fn lock_terminal<'a>(
        &'a self,
        terminal_id: &'a str,
    ) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>> {
        Box::pin(async move {
            let locked = self.lock_local(terminal_id, None).await?;
            Some(Box::new(locked) as Box<dyn WakeTerminal + 'a>)
        })
    }

    /// `withheld` must be this host's own pane record; any other record locks nothing.
    fn lock_withheld_terminal<'a>(
        &'a self,
        terminal_id: &'a str,
        withheld: &'a (dyn Any + Send + Sync),
    ) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>> {
        Box::pin(async move {
            let withheld = withheld.downcast_ref::<PaneIdentity>()?;
            let locked = self.lock_local(terminal_id, Some(withheld.clone())).await?;
            Some(Box::new(locked) as Box<dyn WakeTerminal + 'a>)
        })
    }

    fn node_composer<'a>(
        &'a self,
        terminal_id: &'a str,
        machine_id: &'a str,
    ) -> BoxFut<'a, NodeComposer> {
        Box::pin(async move { node::composer(terminal_id, machine_id) })
    }

    /// No SDK resumer exists natively, so an SDK route has no channel (Python's
    /// `no_live_wake_channel` when `_sdk_resumer` is None).
    fn wake_sdk<'a>(&'a self, _session: Uuid, _prompt: &'a str) -> BoxFut<'a, WakeEffect> {
        Box::pin(async { WakeEffect::Unavailable })
    }

    fn record_wake(&self, session: Uuid, sent_at: DateTime<Utc>) -> BoxFut<'_, ()> {
        Box::pin(record::record_wake(&self.pool, session, sent_at))
    }
}
