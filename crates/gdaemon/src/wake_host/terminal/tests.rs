//! Local terminal wakes through the gterminals test pane (D4): the verified-submit lease, the
//! composer and turn reads under it, focus holds and their release, and the guard that rechecks
//! every physical write (Python's events/wake.py terminal path, wake.py:235-245 for release).

#[cfg(all(test, unix))]
#[path = "tests/restart_handover.rs"]
mod restart_handover;

#[path = "tests/restart_reconciliation.rs"]
mod restart_reconciliation;

#[cfg(test)]
#[path = "tests/composer_feed.rs"]
mod composer_feed;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "tests/host_settle.rs"]
mod host_settle;

#[path = "tests/launch_prompt.rs"]
mod launch_prompt;

#[cfg(test)]
#[path = "tests/lost_lease.rs"]
mod lost_lease;

use std::collections::{HashMap, HashSet};
use std::future::poll_fn;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::Poll;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use gobby_agents::attention::{AttentionState, AttentionStore};
use gobby_agents::host::{
    AttentionHost, ComposerActivity, ComposerState, ForegroundProcess, NodeComposer,
    ResponseTargetError, ResponseTerminal, WakeEffect, WakeState, WakeTerminal,
};
use gobby_agents::messaging::wake::{
    LiveWake, LiveWakeDispatcher, WAKE_PROMPT, WakeMethod, WakeRequest,
};
use gobby_core::admission::Caller;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_terminals::composer_ledger::{BlockReason, ComposerLedger, ComposerRead};
use gobby_terminals::control::ControlError;
use gobby_terminals::leases::{Attachment, Backend, Registry, Requester, Viewer};
use gobby_terminals::repository::Terminal;
use gobby_terminals::write::verified_submit::{ComposerProbe, ComposerState as Screen};
use gobby_terminals::write::{
    Coordinator, Delivery, Kind, Origin, Runtime, Runtimes, Step, WriteFailure,
};
use gobby_terminals::write_api::{Route, TokenSlot};
use serde_json::{Value, json};
use tokio::sync::mpsc::Receiver;
use tokio::sync::{Mutex, Notify, oneshot};
use tokio::task::unconstrained;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use super::super::tests::{Hub, LOCAL, PROJECT, id};
use super::super::{
    NativeAttentionHost, NativeWebChatWake, SlotRoute, focus_observer, load_ledger,
};
use super::{PaneForeground, ResolvedRoute, TerminalHandles, TerminalRoute, TurnProbe};
use crate::run_terminal::{RunHost, RunHostControl};
use crate::state::TerminalRouteSlot;

#[path = "stored_pane.rs"]
mod stored_pane;

/// A write route published once, for the life of the rig.
struct FixedRoute(ResolvedRoute);

impl TerminalRoute for FixedRoute {
    fn resolve(&self) -> Option<ResolvedRoute> {
        Some(self.0.clone())
    }
}

/// The pane's host epoch, as `Hub::terminal` records it.
const EPOCH: &str = "fixture";
/// Python's open-turn fingerprint for a transcript turn in flight.
const TURN_OPEN: &str = "transcript-turn-open";

/// A change the pane makes to the world at one point of a wake.
#[derive(Clone, Copy)]
enum Interrupt {
    HoldPasteReceipt,
    /// The next turn read waits for `turn_resumed` after signalling `turn_held`.
    HoldTurn,
    /// The agent CLI exits to its shell.
    BareShell,
    /// The pane is replaced: a new attempt of the same terminal.
    ReplacePane(Uuid),
    /// The terminal is bound to another session.
    Rebind {
        terminal: Uuid,
        session: Uuid,
    },
    /// The terminal loses its session binding; its row stays live.
    Unbind(Uuid),
    /// The pane's process is replaced under the same terminal and attempt.
    NewProcess(Uuid),
    /// The pane moves to another host locator under the same terminal and attempt.
    MoveLocator(Uuid),
    /// The transcript's turn answer changes: `None` reads as a probe failure.
    Turn(Option<bool>),
    /// The session reads its mailbox.
    MailboxRead(Uuid),
    /// The session's status changes.
    Status(Uuid, &'static str),
    /// The operator types into the composer.
    Draft(Uuid),
    /// The session row is touched: its update moves by a millisecond.
    Touch(Uuid),
}

struct PausedReceipt {
    text_written: oneshot::Sender<()>,
    settle: oneshot::Receiver<()>,
}

/// The test pane: the terminal runtime, its screen, the transcript turn and the foreground.
struct Pane {
    pool: Arc<Pool>,
    leases: Arc<Registry>,
    ledger: Arc<Mutex<ComposerLedger>>,
    writes: StdMutex<Vec<(Kind, String)>>,
    /// The composer text on screen.
    frame: StdMutex<Option<String>>,
    unreadable: AtomicBool,
    /// The transcript's answer: `None` reads as a probe failure.
    turn: StdMutex<Option<bool>>,
    turn_reads: AtomicUsize,
    capacity_transcript: StdMutex<
        Option<(
            gobby_sessions::transcripts::paths::TranscriptFolders,
            std::path::PathBuf,
        )>,
    >,
    foreground: StdMutex<ForegroundProcess>,
    foreground_reads: AtomicUsize,
    /// Fires once, after the first text write.
    after_paste: StdMutex<Option<Interrupt>>,
    after_first_delete: StdMutex<Option<Interrupt>>,
    uncertain_delete: AtomicBool,
    uncertain_enter: AtomicBool,
    edit_before_revision_check: AtomicBool,
    /// Fires once, on the first foreground read.
    on_foreground: StdMutex<Option<Interrupt>>,
    /// Fires once, on the first turn read.
    on_turn: StdMutex<Option<Interrupt>>,
    /// Once set, the next turn read waits for `turn_resumed` after signalling `turn_held`.
    hold_turn: AtomicBool,
    turn_held: Notify,
    paste_held: Notify,
    paste_resumed: Notify,
    launch_entered: Notify,
    turn_resumed: Notify,
    uncertain_paste: AtomicBool,
    paused_receipt: StdMutex<Option<PausedReceipt>>,
    viewers: Mutex<HashMap<Uuid, (Attachment, Requester)>>,
}

impl Pane {
    fn writes(&self) -> Vec<(Kind, String)> {
        self.writes.lock().unwrap().clone()
    }

    fn kinds(&self) -> Vec<Kind> {
        self.writes().into_iter().map(|(kind, _)| kind).collect()
    }

    fn arm(slot: &StdMutex<Option<Interrupt>>, interrupt: Interrupt) {
        *slot.lock().unwrap() = Some(interrupt);
    }

    async fn take_and_fire(&self, slot: &StdMutex<Option<Interrupt>>) {
        let interrupt = slot.lock().unwrap().take();
        if let Some(interrupt) = interrupt {
            self.fire(interrupt).await;
        }
    }

    async fn focus(&self, terminal: Uuid, focused: bool) {
        let mut viewers = self.viewers.lock().await;
        let (attachment, requester) = match viewers.get(&terminal) {
            Some(viewer) => *viewer,
            None => {
                let requester = Requester {
                    connection: Uuid::new_v4(),
                    caller: Uuid::new_v4(),
                };
                let attachment = self
                    .leases
                    .attach(terminal, requester, Viewer::Gclient, Backend::Native)
                    .await
                    .expect("the fixture viewer attaches");
                viewers.insert(terminal, (attachment, requester));
                (attachment, requester)
            }
        };
        self.leases
            .set_focus(attachment, requester, focused)
            .await
            .expect("the fixture viewer reports focus");
    }

    async fn execute(&self, statement: &str, params: &[&(dyn ToSql + Sync)]) {
        self.pool
            .get()
            .await
            .expect("a fixture connection")
            .execute(statement, params)
            .await
            .expect("the fixture statement runs");
    }

    async fn fire(&self, interrupt: Interrupt) {
        match interrupt {
            Interrupt::HoldPasteReceipt => {
                self.paste_held.notify_one();
                self.paste_resumed.notified().await;
            }
            Interrupt::HoldTurn => self.hold_turn.store(true, Ordering::SeqCst),
            Interrupt::BareShell => *self.foreground.lock().unwrap() = ForegroundProcess::BareShell,
            Interrupt::ReplacePane(terminal) => {
                self.execute(
                    "UPDATE terminals SET attempt_generation = attempt_generation + 1
                     WHERE id = $1",
                    &[&terminal],
                )
                .await;
            }
            Interrupt::Rebind { terminal, session } => {
                self.execute(
                    "UPDATE terminals SET session_id = $2 WHERE id = $1",
                    &[&terminal, &session],
                )
                .await;
            }
            Interrupt::Unbind(terminal) => {
                self.execute(
                    "UPDATE terminals SET session_id = NULL WHERE id = $1",
                    &[&terminal],
                )
                .await;
            }
            Interrupt::NewProcess(terminal) => {
                self.execute(
                    "UPDATE terminals
                     SET process = jsonb_build_object(
                         'pid', COALESCE((process->>'pid')::int, 0) + 1)
                     WHERE id = $1",
                    &[&terminal],
                )
                .await;
            }
            Interrupt::MoveLocator(terminal) => {
                self.execute(
                    "UPDATE terminals SET locator_key = locator_key || ':moved' WHERE id = $1",
                    &[&terminal],
                )
                .await;
            }
            Interrupt::Turn(open) => *self.turn.lock().unwrap() = open,
            Interrupt::MailboxRead(session) => {
                self.execute(
                    "UPDATE inter_session_messages SET delivered_at = now()
                     WHERE to_session = $1",
                    &[&session],
                )
                .await;
            }
            Interrupt::Status(session, status) => {
                self.execute(
                    "UPDATE sessions SET status = $2 WHERE id = $1",
                    &[&session, &status],
                )
                .await;
            }
            Interrupt::Draft(terminal) => {
                let step = Step {
                    kind: Kind::Text,
                    payload: "operator draft".into(),
                    submit: false,
                };
                self.ledger.lock().await.observe_write(
                    &terminal.to_string(),
                    Origin::Operator,
                    &step,
                    true,
                    0.0,
                );
                *self.frame.lock().unwrap() = Some(step.payload);
            }
            Interrupt::Touch(session) => {
                self.execute(
                    "UPDATE sessions SET updated_at = updated_at + INTERVAL '1 millisecond'
                     WHERE id = $1",
                    &[&session],
                )
                .await;
            }
        }
    }
}

impl Runtime for Pane {
    fn write_with_input_revision<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
        ledger: Arc<Mutex<ComposerLedger>>,
        revision: u64,
    ) -> BoxFut<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            let mut ledger = ledger.lock().await;
            if self
                .edit_before_revision_check
                .swap(false, Ordering::SeqCst)
            {
                ledger.observe_write(
                    &terminal.id.to_string(),
                    Origin::Operator,
                    &Step {
                        kind: Kind::Key,
                        payload: "left".into(),
                        submit: false,
                    },
                    true,
                    1.0,
                );
            }
            let current = ledger.input_revision(
                &terminal.id.to_string(),
                terminal.host_epoch.as_deref().unwrap_or_default(),
            );
            drop(ledger);
            if current != Some(revision) {
                return Err(WriteFailure {
                    stage: gobby_terminals::write::Stage::None,
                    code: "composer_input_changed".into(),
                    detail: "fixture input revision changed".into(),
                });
            }
            self.write(terminal, step).await
        })
    }

    fn write<'a>(
        &'a self,
        terminal: &'a Terminal,
        step: &'a Step,
    ) -> BoxFut<'a, Result<Delivery, WriteFailure>> {
        Box::pin(async move {
            self.writes
                .lock()
                .unwrap()
                .push((step.kind, step.payload.clone()));
            let id = terminal.id.to_string();
            match step.kind {
                Kind::Text | Kind::Paste => {
                    if step.kind == Kind::Text {
                        self.ledger.lock().await.observe_write(
                            &id,
                            Origin::Daemon,
                            step,
                            true,
                            0.0,
                        );
                    }
                    *self.frame.lock().unwrap() = Some(step.payload.clone());
                    self.take_and_fire(&self.after_paste).await;
                    let paused_receipt = self.paused_receipt.lock().unwrap().take();
                    if let Some(PausedReceipt {
                        text_written,
                        settle,
                    }) = paused_receipt
                    {
                        text_written.send(()).unwrap();
                        settle.await.unwrap();
                        self.ledger.lock().await.block(&id, BlockReason::Gap);
                        return Ok(Delivery::Uncertain {
                            detail: "fixture lost the acknowledgement".into(),
                        });
                    }
                    if self.uncertain_paste.load(Ordering::SeqCst) {
                        return Ok(Delivery::Uncertain {
                            detail: "fixture lost the acknowledgement".into(),
                        });
                    }
                }
                Kind::Key => {
                    if matches!(
                        step.payload.as_str(),
                        "insert" | "delete" | "ctrl_k" | "backspace" | "ctrl_u"
                    ) {
                        if step.payload == "delete" {
                            self.take_and_fire(&self.after_first_delete).await;
                            if self.uncertain_delete.swap(false, Ordering::SeqCst) {
                                return Ok(Delivery::Uncertain {
                                    detail: "fixture lost the delete receipt".into(),
                                });
                            }
                        }
                        return Ok(Delivery::Delivered);
                    }
                    assert_eq!(step.payload, "enter");
                    *self.frame.lock().unwrap() = None;
                    let mut ledger = self.ledger.lock().await;
                    ledger.observe_write(&id, Origin::Daemon, step, true, 0.0);
                    ledger.record_submit(&id, true);
                    self.launch_entered.notify_one();
                    if self.uncertain_enter.load(Ordering::SeqCst) {
                        ledger.block(&id, BlockReason::Gap);
                        return Ok(Delivery::Uncertain {
                            detail: "fixture lost the enter receipt".into(),
                        });
                    }
                }
                Kind::Input => {
                    self.ledger
                        .lock()
                        .await
                        .observe_write(&id, Origin::Operator, step, true, 0.0);
                }
            }
            Ok(Delivery::Delivered)
        })
    }
}

impl ComposerProbe for Pane {
    fn read<'a>(&'a self, _: &'a Terminal) -> BoxFut<'a, Screen> {
        Box::pin(async {
            if self.unreadable.load(Ordering::SeqCst) {
                return Screen::Unreadable;
            }
            self.frame
                .lock()
                .unwrap()
                .clone()
                .map_or(Screen::Empty, Screen::Draft)
        })
    }
}

impl TurnProbe for Pane {
    fn turn_open(&self, _session: Uuid) -> BoxFut<'_, Option<bool>> {
        Box::pin(async {
            self.turn_reads.fetch_add(1, Ordering::SeqCst);
            self.take_and_fire(&self.on_turn).await;
            if self.hold_turn.swap(false, Ordering::SeqCst) {
                self.turn_held.notify_one();
                self.turn_resumed.notified().await;
            }
            *self.turn.lock().unwrap()
        })
    }

    fn capacity_current<'a>(
        &'a self,
        _session: Uuid,
        episode: &'a gobby_agents::watchdog_recovery::provider::SpawnedCapacityEpisode<'_>,
    ) -> BoxFut<'a, bool> {
        Box::pin(async move {
            let configured = self.capacity_transcript.lock().unwrap().clone();
            let Some((folders, path)) = configured else {
                return false;
            };
            gobby_sessions::tail_cursor::read_watchdog(&folders, "codex", &path)
                .await
                .is_some_and(|snapshot| episode.matches(&snapshot))
        })
    }
}

impl PaneForeground for Pane {
    fn foreground<'a>(&'a self, _terminal: &'a Terminal) -> BoxFut<'a, ForegroundProcess> {
        Box::pin(async {
            self.foreground_reads.fetch_add(1, Ordering::SeqCst);
            self.take_and_fire(&self.on_foreground).await;
            *self.foreground.lock().unwrap()
        })
    }
}

impl RunHost for Pane {
    fn open(&self) -> BoxFut<'_, Result<Box<dyn RunHostControl>, ControlError>> {
        panic!("a wake opens no terminal host")
    }

    fn pid(&self) -> Option<u32> {
        None
    }
}

/// A hub whose host writes through the test pane.
struct Rig {
    hub: Hub,
    pane: Arc<Pane>,
    /// Set when the rig's host resolves its route from a serve slot, as production builds it.
    published: Option<Published>,
    _events: Receiver<gobby_terminals::leases::LifecycleEvent>,
}

/// A host built as serve builds it: over the route slot, with the production focus observer.
struct Published {
    host: Arc<NativeAttentionHost>,
    slot: TerminalRouteSlot,
    coordinator: Arc<Coordinator>,
    dispatcher: Arc<LiveWakeDispatcher>,
}

impl Rig {
    async fn new() -> Result<Self> {
        Self::build(None).await
    }

    /// A rig whose host resolves the route from an empty serve slot and reads `ledger`.
    async fn published(ledger: ComposerLedger) -> Result<Self> {
        Self::published_shared(Arc::new(Mutex::new(ledger))).await
    }

    async fn published_shared(ledger: Arc<Mutex<ComposerLedger>>) -> Result<Self> {
        Self::build(Some(ledger)).await
    }

    async fn build(published: Option<Arc<Mutex<ComposerLedger>>>) -> Result<Self> {
        let mut built = None;
        let hub = Hub::with(|pool| {
            let (registry, events) = Registry::new(16);
            let leases = Arc::new(registry);
            let publish = published.is_some();
            let ledger = published.unwrap_or_default();
            let pane = Arc::new(Pane {
                pool: Arc::clone(pool),
                leases: Arc::clone(&leases),
                ledger: Arc::clone(&ledger),
                writes: StdMutex::default(),
                frame: StdMutex::default(),
                unreadable: AtomicBool::new(false),
                turn: StdMutex::new(Some(false)),
                turn_reads: AtomicUsize::new(0),
                capacity_transcript: StdMutex::default(),
                foreground: StdMutex::new(ForegroundProcess::AgentCli),
                foreground_reads: AtomicUsize::new(0),
                after_paste: StdMutex::default(),
                after_first_delete: StdMutex::default(),
                uncertain_delete: AtomicBool::new(false),
                uncertain_enter: AtomicBool::new(false),
                edit_before_revision_check: AtomicBool::new(false),
                on_foreground: StdMutex::default(),
                on_turn: StdMutex::default(),
                hold_turn: AtomicBool::new(false),
                turn_held: Notify::new(),
                paste_held: Notify::new(),
                paste_resumed: Notify::new(),
                launch_entered: Notify::new(),
                turn_resumed: Notify::new(),
                uncertain_paste: AtomicBool::new(false),
                paused_receipt: StdMutex::default(),
                viewers: Mutex::default(),
            });
            let runtime: Arc<dyn Runtime> = pane.clone();
            let coordinator = Arc::new(Coordinator::new(
                Arc::clone(pool),
                Arc::clone(&leases),
                Runtimes {
                    native: Some(runtime),
                },
            ));
            let attention = Arc::new(AttentionStore::new(
                Arc::clone(pool),
                || (Utc::now(), Instant::now()),
                |_| Box::pin(async {}),
            ));
            let handles = |route: Arc<dyn TerminalRoute>| TerminalHandles {
                route,
                ledger,
                probe: pane.clone(),
                turn: pane.clone(),
                foreground: pane.clone(),
                attention,
                screen: pane.clone(),
                lease: Arc::default(),
            };
            if !publish {
                built = Some((Arc::clone(&pane), events, None));
                return Some(handles(Arc::new(FixedRoute(ResolvedRoute {
                    coordinator,
                    leases,
                }))));
            }
            let slot = TerminalRouteSlot::default();
            let dispatcher = Arc::new(LiveWakeDispatcher::default());
            let host = Arc::new_cyclic(|host| {
                let observer = focus_observer(
                    host.clone(),
                    Arc::clone(&dispatcher),
                    Arc::new(NativeWebChatWake),
                );
                let route = SlotRoute::new(Arc::clone(&slot), observer);
                let handles = handles(Arc::new(route));
                NativeAttentionHost::new(Arc::clone(pool), LOCAL, Some(handles), Arc::new(|_| {}))
            });
            let published = Published {
                host,
                slot,
                coordinator,
                dispatcher,
            };
            built = Some((Arc::clone(&pane), events, Some(published)));
            None
        })
        .await?;
        let (pane, events, published) = built.context("the rig built its pane")?;
        Ok(Self {
            hub,
            pane,
            published,
            _events: events,
        })
    }

    /// The host this rig dispatches through.
    fn host(&self) -> &NativeAttentionHost {
        self.published
            .as_ref()
            .map_or(&self.hub.host, |published| &published.host)
    }

    /// Publishes the rig's write route into its serve slot, as a native runtime start does.
    fn publish(&self) -> Result<()> {
        let published = self.published.as_ref().context("a published rig")?;
        let route = Route::new(Arc::clone(&published.coordinator), TokenSlot::default());
        *published
            .slot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(route));
        Ok(())
    }

    /// Session `n`, idle with unread mail at depth `depth`, bound to its own live terminal
    /// `n + 1` with an empty composer. Returns (session, terminal).
    async fn seat_at(&self, n: u128, depth: i32) -> Result<(Uuid, Uuid)> {
        let (session, terminal) = (id(n), id(n + 1));
        self.hub
            .session(
                session,
                "idle",
                depth,
                "terminal",
                Some(json!({ "gobby_terminal_id": terminal.to_string() })),
            )
            .await?;
        self.hub
            .terminal(terminal, LOCAL, PROJECT, "live", Some(session))
            .await?;
        self.hub.message(session, None).await?;
        self.pane
            .ledger
            .lock()
            .await
            .record_spawn(&terminal.to_string(), EPOCH);
        Ok((session, terminal))
    }

    async fn seat(&self, n: u128) -> Result<(Uuid, Uuid)> {
        self.seat_at(n, 0).await
    }

    async fn dispatch_with(
        &self,
        dispatcher: &LiveWakeDispatcher,
        session: Uuid,
        expected: Option<&str>,
    ) -> Result<LiveWake> {
        let request = WakeRequest {
            session,
            prompt: WAKE_PROMPT,
            require_unread: true,
            bypass_debounce: true,
            expected_terminal: expected,
        };
        Ok(dispatcher
            .dispatch(self.host(), &NativeWebChatWake, request)
            .await?)
    }

    async fn dispatch(&self, session: Uuid) -> Result<LiveWake> {
        self.dispatch_with(&LiveWakeDispatcher::default(), session, None)
            .await
    }

    async fn dispatch_after_restart(&self, session: Uuid) -> Result<LiveWake> {
        let (leases, _events) = Registry::new(16);
        let leases = Arc::new(leases);
        let pool = Arc::clone(&self.hub.pool);
        let coordinator = Arc::new(Coordinator::new(
            Arc::clone(&pool),
            Arc::clone(&leases),
            Runtimes {
                native: Some(self.pane.clone()),
            },
        ));
        let host = NativeAttentionHost::new(
            Arc::clone(&pool),
            LOCAL,
            Some(TerminalHandles {
                route: Arc::new(FixedRoute(ResolvedRoute {
                    coordinator,
                    leases,
                })),
                ledger: Arc::clone(&self.pane.ledger),
                probe: self.pane.clone(),
                turn: self.pane.clone(),
                foreground: self.pane.clone(),
                attention: Arc::new(AttentionStore::new(
                    pool,
                    || (Utc::now(), Instant::now()),
                    |_| Box::pin(async {}),
                )),
                screen: self.pane.clone(),
                lease: Arc::default(),
            }),
            Arc::new(|_| {}),
        );
        Ok(LiveWakeDispatcher::default()
            .dispatch(
                &host,
                &NativeWebChatWake,
                WakeRequest {
                    session,
                    prompt: WAKE_PROMPT,
                    require_unread: true,
                    bypass_debounce: true,
                    expected_terminal: None,
                },
            )
            .await?)
    }

    async fn release(&self, dispatcher: &LiveWakeDispatcher, terminal: Uuid) {
        self.host()
            .release_focus(dispatcher, &NativeWebChatWake, terminal)
            .await;
    }

    async fn ledger(&self, terminal: Uuid) -> ComposerRead {
        self.pane
            .ledger
            .lock()
            .await
            .read_for_delivery(&terminal.to_string())
    }

    async fn sent_at(&self, session: Uuid) -> Result<Option<Value>> {
        let variables = self.hub.stored_variables(session).await?;
        Ok(variables.and_then(|variables| variables.get("live_wake_sent_at").cloned()))
    }

    async fn status(&self, session: Uuid) -> Result<String> {
        Ok(self
            .hub
            .pool
            .get()
            .await?
            .query_one("SELECT status FROM sessions WHERE id = $1", &[&session])
            .await?
            .get(0))
    }

    /// The session row's (status, updated_at, last_activity).
    async fn row(&self, session: Uuid) -> Result<(String, DateTime<Utc>, DateTime<Utc>)> {
        let row = self
            .hub
            .pool
            .get()
            .await?
            .query_one(
                "SELECT status, updated_at, last_activity FROM sessions WHERE id = $1",
                &[&session],
            )
            .await?;
        Ok((row.get(0), row.get(1), row.get(2)))
    }

    /// The session's attention item: (state, reason, fingerprint), when a row exists.
    async fn attention(
        &self,
        session: Uuid,
    ) -> Result<Option<(Option<String>, Option<String>, Option<String>)>> {
        let row = self
            .hub
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT state, reason, fingerprint FROM attention_states WHERE entry_id = $1",
                &[&format!("session:{session}")],
            )
            .await?;
        Ok(row.map(|row| (row.get(0), row.get(1), row.get(2))))
    }
}

fn delivered() -> LiveWake {
    LiveWake::Delivered(WakeMethod::Terminal)
}

fn skipped(reason: &'static str) -> LiveWake {
    LiveWake::Deferred(Some(WakeMethod::Terminal), reason)
}

#[tokio::test]
async fn wake_replay_preserves_the_live_dispatcher_refusals() -> Result<()> {
    use crate::wake_host::replay::{Dispatch, WakeReplay, tests};

    let rig = Rig::published(ComposerLedger::default()).await?;
    rig.publish()?;
    let (draft, draft_terminal) = rig.seat(410).await?;
    let (blocked, blocked_terminal) = rig.seat(412).await?;
    let (focused, focused_terminal) = rig.seat(414).await?;
    let (handoff, _) = rig.seat(416).await?;
    rig.pane.fire(Interrupt::Draft(draft_terminal)).await;
    rig.pane
        .ledger
        .lock()
        .await
        .block(&blocked_terminal.to_string(), BlockReason::Gap);
    rig.pane.focus(focused_terminal, true).await;
    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET status = 'awaiting_handoff' WHERE id = $1",
            &[&handoff],
        )
        .await?;
    let fence = tests::bind_fence(&rig.hub).await?;
    for session in [draft, blocked, focused, handoff] {
        tests::message(&rig.hub, session, Utc::now()).await?;
    }
    let published = rig.published.as_ref().context("published test terminal")?;
    let host = Arc::clone(&published.host);
    let dispatcher = Arc::clone(&published.dispatcher);
    let answers = Arc::new(StdMutex::new(Vec::new()));
    let dispatch: Arc<Dispatch> = Arc::new({
        let answers = Arc::clone(&answers);
        move |session| -> gobby_core::route_family::BoxFut<'static, _> {
            let (host, dispatcher, answers) = (
                Arc::clone(&host),
                Arc::clone(&dispatcher),
                Arc::clone(&answers),
            );
            Box::pin(async move {
                let answer = dispatcher
                    .dispatch(
                        host.as_ref(),
                        &NativeWebChatWake,
                        WakeRequest {
                            session,
                            prompt: WAKE_PROMPT,
                            require_unread: true,
                            bypass_debounce: false,
                            expected_terminal: None,
                        },
                    )
                    .await?;
                answers.lock().unwrap().push((session, answer));
                Ok(answer)
            })
        }
    });
    let replay = WakeReplay::new(Arc::clone(&rig.hub.pool), LOCAL, dispatch);

    replay.open(fence).await?;

    let mut actual = answers.lock().unwrap().clone();
    actual.sort_unstable_by_key(|(session, _)| *session);
    assert_eq!(
        actual,
        [
            (draft, skipped("composer_occupied")),
            (blocked, skipped("composer_unconfirmed")),
            (focused, skipped("pane_focused")),
            (
                handoff,
                LiveWake::Deferred(None, "session_awaiting_handoff")
            ),
        ]
    );
    assert!(rig.pane.writes().is_empty());
    let queued = rig
        .hub
        .pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM inter_session_messages
         WHERE delivered_at IS NULL AND metadata_json ->> 'wake_requested' = 'true'",
            &[],
        )
        .await?;
    assert_eq!(queued.get::<_, i64>(0), 4);
    Ok(())
}

fn wake_typed() -> Vec<(Kind, String)> {
    vec![
        (Kind::Text, WAKE_PROMPT.to_owned()),
        (Kind::Key, "enter".to_owned()),
    ]
}

#[tokio::test]
async fn a_new_notice_takes_a_wake_after_a_deferral_or_read() -> Result<()> {
    use gobby_agents::messaging::mailbox::{Message, WakeDispatcher};

    use crate::wake_host::replay::{Dispatch, WakeReplay, tests};

    let rig = Rig::published(ComposerLedger::default()).await?;
    rig.publish()?;
    let (session, terminal) = rig.seat(418).await?;
    rig.pane
        .ledger
        .lock()
        .await
        .block(&terminal.to_string(), BlockReason::Gap);
    let fence = tests::bind_fence(&rig.hub).await?;
    tests::message(&rig.hub, session, Utc::now()).await?;
    let published = rig.published.as_ref().context("a published rig")?;
    let request = |session| WakeRequest {
        session,
        prompt: WAKE_PROMPT,
        require_unread: true,
        bypass_debounce: false,
        expected_terminal: None,
    };
    let dispatch: Arc<Dispatch> = Arc::new({
        let host = Arc::clone(&published.host);
        let dispatcher = Arc::clone(&published.dispatcher);
        move |recipient| -> gobby_core::route_family::BoxFut<'static, _> {
            let host = Arc::clone(&host);
            let dispatcher = Arc::clone(&dispatcher);
            Box::pin(async move {
                dispatcher
                    .dispatch(host.as_ref(), &NativeWebChatWake, request(recipient))
                    .await
            })
        }
    });
    let replay = WakeReplay::new(Arc::clone(&rig.hub.pool), LOCAL, dispatch);
    replay.open(fence).await?;
    assert!(rig.pane.writes().is_empty());
    assert!(rig.sent_at(session).await?.is_none());

    rig.pane.ledger.lock().await.release(&terminal.to_string());
    for _ in 0..2 {
        let sent_at = Utc::now();
        let notice = Message {
            id: tests::message(&rig.hub, session, sent_at).await?,
            from_session: session,
            to_session: session,
            content: "fixture".into(),
            priority: "normal".into(),
            message_type: "message".into(),
            metadata: Some(json!({"wake_requested": true})),
            sent_at,
            delivered_at: None,
        };
        let outcomes = replay.dispatch(std::slice::from_ref(&notice)).await?;
        assert_eq!(outcomes[0].message_id, notice.id);
        assert!(outcomes[0].delivered, "{:?}", outcomes[0]);
        let repeated = replay.dispatch(std::slice::from_ref(&notice)).await?;
        assert!(!repeated[0].delivered);
        rig.hub
            .pool
            .get()
            .await?
            .execute(
                "UPDATE inter_session_messages SET delivered_at = clock_timestamp()
                 WHERE to_session = $1",
                &[&session],
            )
            .await?;
    }
    assert!(rig.sent_at(session).await?.is_some());
    assert_eq!(rig.pane.writes(), [wake_typed(), wake_typed()].concat());
    Ok(())
}

fn held_wake() -> ComposerRead {
    ComposerRead::Held {
        text: Some(WAKE_PROMPT.to_owned()),
        unsubmitted: true,
    }
}

async fn activity_of(rig: &Rig, session: Uuid, terminal: Uuid) -> Result<ComposerActivity> {
    let terminal = terminal.to_string();
    let mut locked = rig
        .hub
        .host
        .lock_terminal(&terminal)
        .await
        .context("a bound live terminal locks")?;
    Ok(locked.activity(session).await)
}

/// T1, a declared guard that passes in RED: an id that names no bound live local terminal
/// locks nothing, so the wake answers `send_keys_target_unconfirmed`.
#[tokio::test]
async fn an_unbound_or_stale_terminal_locks_nothing() -> Result<()> {
    let rig = Rig::new().await?;
    let pending = id(1);
    rig.hub
        .terminal(pending, LOCAL, PROJECT, "pending", None)
        .await?;
    let remote = id(2);
    rig.hub
        .terminal(remote, super::super::tests::NODE, PROJECT, "live", None)
        .await?;
    for terminal in [
        "not-a-terminal".to_owned(),
        id(3).to_string(),
        pending.to_string(),
        remote.to_string(),
    ] {
        assert!(
            rig.hub.host.lock_terminal(&terminal).await.is_none(),
            "{terminal} locked"
        );
    }
    assert!(rig.pane.writes().is_empty());
    Ok(())
}

/// T2: the activity read maps the composer ledger and the transcript turn, Python's
/// probe_terminal_activity (wake_activity.py) with composer_ledger.py:215-228.
#[tokio::test]
async fn activity_maps_the_ledger_and_the_turn() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, terminal) = rig.seat(10).await?;
    let key = terminal.to_string();
    let activity = |state, blocked: Option<&str>, turn: Option<&str>| ComposerActivity {
        state,
        blocked_reason: blocked.map(str::to_owned),
        open_turn_fingerprint: turn.map(str::to_owned),
    };

    assert_eq!(
        activity_of(&rig, session, terminal).await?,
        activity(ComposerState::Empty, None, None)
    );

    let typed = Step {
        kind: Kind::Text,
        payload: WAKE_PROMPT.into(),
        submit: false,
    };
    rig.pane
        .ledger
        .lock()
        .await
        .observe_write(&key, Origin::Daemon, &typed, true, 0.0);
    assert_eq!(
        activity_of(&rig, session, terminal).await?,
        activity(
            ComposerState::Held {
                text: WAKE_PROMPT.into(),
                unsubmitted: true
            },
            None,
            None
        )
    );

    rig.pane.ledger.lock().await.release(&key);
    rig.pane.fire(Interrupt::Draft(terminal)).await;
    assert_eq!(
        activity_of(&rig, session, terminal).await?,
        activity(ComposerState::Draft, None, None)
    );

    rig.pane.ledger.lock().await.release(&key);
    rig.pane.ledger.lock().await.block(&key, BlockReason::Gap);
    assert_eq!(
        activity_of(&rig, session, terminal).await?,
        activity(ComposerState::Unknown, Some("gap"), None)
    );

    rig.pane.ledger.lock().await.release(&key);
    *rig.pane.turn.lock().unwrap() = Some(true);
    assert_eq!(
        activity_of(&rig, session, terminal).await?,
        activity(ComposerState::Empty, None, Some(TURN_OPEN))
    );

    *rig.pane.turn.lock().unwrap() = None;
    assert_eq!(
        activity_of(&rig, session, terminal).await?.state,
        ComposerState::Unknown,
        "a failed turn read is unknown"
    );
    Ok(())
}

/// T3: a focused pane withholds the wake and remembers it; the last focus release
/// re-dispatches it exactly once, to that terminal, while the mailbox is unread.
#[tokio::test]
async fn a_focus_release_redispatches_the_withheld_wake_once() -> Result<()> {
    let rig = Rig::new().await?;
    let dispatcher = LiveWakeDispatcher::default();

    // Focus already released before the wake: nothing is held and the wake goes out now.
    let (early, early_terminal) = rig.seat(20).await?;
    rig.pane.focus(early_terminal, true).await;
    rig.pane.focus(early_terminal, false).await;
    assert_eq!(
        rig.dispatch_with(&dispatcher, early, None).await?,
        delivered()
    );
    rig.release(&dispatcher, early_terminal).await;
    assert_eq!(
        rig.pane.writes(),
        wake_typed(),
        "no second wake after release"
    );

    // Held, then released after the viewer leaves: exactly one wake.
    let (session, terminal) = rig.seat(22).await?;
    rig.pane.focus(terminal, true).await;
    assert_eq!(
        rig.dispatch_with(&dispatcher, session, None).await?,
        skipped("pane_focused")
    );
    assert_eq!(rig.pane.writes().len(), 2, "a focused pane takes nothing");
    rig.pane.focus(terminal, false).await;
    rig.release(&dispatcher, terminal).await;
    assert_eq!(rig.pane.writes()[2..], wake_typed()[..]);
    assert!(rig.sent_at(session).await?.is_some());
    rig.release(&dispatcher, terminal).await;
    assert_eq!(
        rig.pane.writes().len(),
        4,
        "a release dispatches each held wake once"
    );
    Ok(())
}

/// T3: a release types nothing when the mailbox was read meanwhile, or when the session was
/// rebound to another terminal that a fresh dispatch would choose.
#[tokio::test]
async fn a_focus_release_types_nothing_once_the_hold_is_stale() -> Result<()> {
    let rig = Rig::new().await?;
    let dispatcher = LiveWakeDispatcher::default();

    let (read, read_terminal) = rig.seat(30).await?;
    rig.pane.focus(read_terminal, true).await;
    assert_eq!(
        rig.dispatch_with(&dispatcher, read, None).await?,
        skipped("pane_focused")
    );
    rig.pane.fire(Interrupt::MailboxRead(read)).await;
    rig.pane.focus(read_terminal, false).await;
    rig.release(&dispatcher, read_terminal).await;

    let (moved, old_terminal) = rig.seat(32).await?;
    rig.pane.focus(old_terminal, true).await;
    assert_eq!(
        rig.dispatch_with(&dispatcher, moved, None).await?,
        skipped("pane_focused")
    );
    let replacement = id(34);
    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "UPDATE terminals SET session_id = NULL WHERE id = $1",
            &[&old_terminal],
        )
        .await?;
    rig.hub
        .terminal(replacement, LOCAL, PROJECT, "live", Some(moved))
        .await?;
    rig.pane
        .ledger
        .lock()
        .await
        .record_spawn(&replacement.to_string(), EPOCH);
    rig.pane.focus(old_terminal, false).await;
    rig.release(&dispatcher, old_terminal).await;

    assert!(rig.pane.writes().is_empty(), "{:?}", rig.pane.writes());
    assert!(rig.sent_at(read).await?.is_none());
    assert!(rig.sent_at(moved).await?.is_none());
    Ok(())
}

/// T3: a wake the release re-dispatches into a pane focused again registers again, without
/// deadlocking the release, and the next release sends it.
#[tokio::test]
async fn a_release_survives_a_redispatch_that_registers_again() -> Result<()> {
    let rig = Rig::new().await?;
    let dispatcher = LiveWakeDispatcher::default();
    let (session, terminal) = rig.seat(40).await?;
    rig.pane.focus(terminal, true).await;
    assert_eq!(
        rig.dispatch_with(&dispatcher, session, None).await?,
        skipped("pane_focused")
    );
    // The viewer refocused before the release ran: the re-dispatch is withheld again.
    tokio::time::timeout(Duration::from_secs(30), rig.release(&dispatcher, terminal))
        .await
        .context("a release that re-registers returns")?;
    assert!(rig.pane.writes().is_empty());
    rig.pane.focus(terminal, false).await;
    rig.release(&dispatcher, terminal).await;
    assert_eq!(rig.pane.writes(), wake_typed());
    Ok(())
}

/// T4: the host answers the pane's foreground for the bound terminal, and the dispatcher
/// refuses a bare shell.
#[tokio::test]
async fn foreground_reports_the_pane_process() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, terminal) = rig.seat(50).await?;
    for (process, expected) in [
        (ForegroundProcess::AgentCli, "agent"),
        (ForegroundProcess::BareShell, "shell"),
        (ForegroundProcess::Unconfirmed, "unconfirmed"),
    ] {
        *rig.pane.foreground.lock().unwrap() = process;
        let terminal = terminal.to_string();
        let mut locked = rig
            .hub
            .host
            .lock_terminal(&terminal)
            .await
            .context("the bound terminal locks")?;
        let answer = match locked.foreground().await {
            ForegroundProcess::AgentCli => "agent",
            ForegroundProcess::BareShell => "shell",
            ForegroundProcess::Unconfirmed => "unconfirmed",
        };
        assert_eq!(answer, expected);
    }
    *rig.pane.foreground.lock().unwrap() = ForegroundProcess::BareShell;
    assert_eq!(
        rig.dispatch(session).await?,
        skipped("send_keys_target_bare_shell")
    );
    assert!(rig.pane.writes().is_empty());
    Ok(())
}

/// T5 and T8: an idle seat with unread mail and an empty composer takes the prompt, then
/// Enter once the composer holds this write's own text, and the wake is recorded.
#[tokio::test]
async fn an_idle_seat_takes_the_prompt_and_its_enter() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, terminal) = rig.seat(60).await?;
    assert_eq!(rig.dispatch(session).await?, delivered());
    assert_eq!(rig.pane.writes(), wake_typed());
    assert_eq!(rig.ledger(terminal).await, ComposerRead::Empty);
    assert!(rig.sent_at(session).await?.is_some(), "live_wake_sent_at");
    Ok(())
}

async fn spawned_seat_with_opaque_composer(rig: &Rig) -> Result<(Uuid, Uuid)> {
    let (session, terminal) = rig.seat_at(610, 1).await?;
    let (parent, _) = rig.seat(620).await?;
    let run = id(630);
    rig.pane
        .execute(
            "INSERT INTO agent_runs
                (id, machine_id, parent_session_id, child_session_id, terminal_id,
                 provider, prompt, status)
             SELECT $1, $2, $3, s.id, $5, s.source, '', 'running'
             FROM sessions s WHERE s.id = $4",
            &[&run, &LOCAL, &parent, &session, &terminal],
        )
        .await;
    rig.pane
        .execute(
            "UPDATE sessions SET agent_run_id = $2, parent_session_id = $3,
                spawned_by_agent_id = $3::uuid::text WHERE id = $1",
            &[&session, &run, &parent],
        )
        .await;
    rig.pane
        .execute(
            "UPDATE terminals SET agent_run_id = $2 WHERE id = $1",
            &[&terminal, &run],
        )
        .await;
    rig.pane
        .ledger
        .lock()
        .await
        .block(&terminal.to_string(), BlockReason::Gap);
    rig.pane.unreadable.store(true, Ordering::SeqCst);
    Ok((session, terminal))
}

fn blind_wipe_keys() -> Vec<(Kind, String)> {
    std::iter::once("insert")
        .chain((0..128).flat_map(|_| ["delete", "ctrl_k"]))
        .chain((0..128).flat_map(|_| ["backspace", "ctrl_u"]))
        .map(|key| (Kind::Key, key.to_owned()))
        .collect()
}

#[tokio::test]
async fn an_idle_spawned_seat_wipes_an_opaque_composer_before_wake() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, terminal) = spawned_seat_with_opaque_composer(&rig).await?;
    assert_eq!(
        activity_of(&rig, session, terminal).await?.state,
        ComposerState::Unknown
    );

    assert_eq!(rig.dispatch(session).await?, delivered());
    let mut expected = blind_wipe_keys();
    expected.extend(wake_typed());
    assert_eq!(rig.pane.writes(), expected);
    assert!(rig.sent_at(session).await?.is_some());
    Ok(())
}

#[tokio::test]
async fn watchdog_capacity_retry_uses_the_spawned_writer_and_refuses_changed_input() -> Result<()> {
    use crate::periodic::idle_watchdog::{
        Effect, IdleRetry, ObservationSet, Pane, Watchdog, WorkBinding,
    };
    use gobby_agents::runs::RunStatus;
    use gobby_agents::watchdog_recovery::Applied;
    use gobby_agents::watchdog_recovery::provider::{
        ProviderAction, ProviderObservation, Seat, SpawnedCapacityEpisode, SpawnedCapacityRetry,
        SpawnedCapacityWriter,
    };
    use gobby_sessions::tail_cursor::read_watchdog;
    use gobby_sessions::transcripts::paths::TranscriptFolders;
    use gobby_terminals::write::verified_submit::spawned_wake_pending;

    let home = tempfile::TempDir::new()?;
    let folder = home.path().join(".codex/sessions");
    std::fs::create_dir_all(&folder)?;
    let path = folder.join("rollout-capacity.jsonl");
    let now = Utc::now();
    let line = |kind, payload: Value| {
        let mut payload = payload;
        payload["type"] = json!(kind);
        json!({"type": "event_msg", "timestamp": now, "payload": payload}).to_string()
    };
    let transcript = [
        line("task_started", json!({})),
        line(
            "error",
            json!({"message": "Selected model is at capacity. Please try a different model.",
                "codex_error_info": "server_overloaded"}),
        ),
        line("task_complete", json!({})),
    ]
    .join("\n")
        + "\n";
    let folders = TranscriptFolders::new(home.path(), None);
    let mut expected = blind_wipe_keys();
    expected.extend([
        (Kind::Text, super::CAPACITY_RETRY_PROMPT.into()),
        (Kind::Key, "enter".into()),
    ]);

    for uncertain in [false, true] {
        std::fs::write(&path, &transcript)?;
        let snapshot = read_watchdog(&folders, "codex", &path)
            .await
            .context("read the fixture transcript")?;
        let rig = Rig::new().await?;
        *rig.pane.capacity_transcript.lock().unwrap() = Some((folders.clone(), path.clone()));
        let (session, terminal) = spawned_seat_with_opaque_composer(&rig).await?;
        let run = id(630);
        let composer = activity_of(&rig, session, terminal).await?;
        assert_eq!(composer.state, ComposerState::Unknown);
        let observed = ProviderObservation {
            seat: Seat::Spawned {
                status: RunStatus::Running,
            },
            source: "codex",
            transcript: &path,
            snapshot: Some(&snapshot),
            pane_capacity: true,
            pane_active: false,
            parked: false,
            focused: false,
            live_turn: false,
            composer: Some(&composer),
            stale: true,
            work_finished: false,
            now,
            attempt_not_before: now - TimeDelta::seconds(1),
            max_reprompt_attempts: 2,
            reasoning_settle: None,
        };
        let key = format!("watchdog-capacity:{run}");
        let observation = |provider| ObservationSet {
            enabled: true,
            coordination_wait: false,
            pane: Pane::Idle,
            interactive_idle_ttl_expired: false,
            recent: false,
            live_transcript: false,
            queued_prompt: false,
            idle_retry: IdleRetry::Due,
            completed: None,
            work_binding: Some(WorkBinding {
                run_task_id: None,
                claimed_tasks: &[],
                step: None,
            }),
            provider,
        };
        let mut recovery = Watchdog::new();
        let retry = SpawnedCapacityRetry {
            writer: rig.host(),
            run,
            session,
            terminal,
            action_key: &key,
        };
        assert_eq!(
            recovery
                .check_with_submit(
                    observation(observed),
                    Some(&retry),
                    async |_| false,
                    async |_| panic!("refusal must not dispatch a different effect"),
                )
                .await,
            None
        );
        assert!(rig.pane.writes().is_empty());

        rig.pane.hold_turn.store(true, Ordering::SeqCst);
        let (superseded, changed) = tokio::join!(
            recovery.check_with_submit(
                observation(observed),
                Some(&retry),
                async |_| true,
                async |_| panic!("a superseded episode must not dispatch a different effect"),
            ),
            async {
                tokio::time::timeout(Duration::from_secs(5), rig.pane.turn_held.notified())
                    .await
                    .context("reach the physical write guard")?;
                let changed = std::fs::write(&path, format!("{transcript}{transcript}"));
                rig.pane.turn_resumed.notify_one();
                changed.context("supersede the capacity episode")
            },
        );
        changed?;
        assert_eq!(superseded, None);
        assert!(rig.pane.writes().is_empty());
        let row = rig
            .hub
            .pool
            .read_snapshot(async |tx| gobby_terminals::repository::get(tx, terminal).await)
            .await?
            .context("read the latch after the episode was superseded")?;
        assert_eq!(
            recovery
                .check_with_submit(
                    observation(observed),
                    Some(&retry),
                    async |_| true,
                    async |_| panic!("the stale episode must be refused at admission"),
                )
                .await,
            None
        );
        let after = rig
            .hub
            .pool
            .read_snapshot(async |tx| gobby_terminals::repository::get(tx, terminal).await)
            .await?
            .context("read the latch after rejecting the stale observation")?;
        assert_eq!(after.unresolved_writes, row.unresolved_writes);
        assert!(rig.pane.writes().is_empty());
        std::fs::write(&path, &transcript)?;
        let snapshot = read_watchdog(&folders, "codex", &path)
            .await
            .context("read the restored capacity fixture")?;
        let observed = ProviderObservation {
            snapshot: Some(&snapshot),
            ..observed
        };
        let episode = SpawnedCapacityEpisode::from_observation(&observed)
            .context("build a verified capacity episode")?;

        // The episode is current, but the session starts working after the guard's first
        // state read: the policy check before the write refuses it.
        let settled = rig.status(session).await?;
        self::Pane::arm(
            &rig.pane.on_foreground,
            Interrupt::Status(session, "active"),
        );
        assert_eq!(
            rig.host()
                .submit_capacity(run, session, terminal, &key, &episode)
                .await,
            Applied::Refused
        );
        assert_eq!(rig.status(session).await?, "active");
        assert!(rig.pane.writes().is_empty());
        rig.pane
            .execute(
                "UPDATE sessions SET status = $2 WHERE id = $1",
                &[&session, &settled],
            )
            .await;

        rig.pane.uncertain_enter.store(uncertain, Ordering::SeqCst);
        let first = recovery
            .check_with_submit(
                observation(observed),
                Some(&retry),
                async |_| true,
                async |_| Applied::Refused,
            )
            .await;
        let expected_action =
            (!uncertain).then_some(Effect::Provider(ProviderAction::RepromptCapacity));
        assert_eq!(first, expected_action);
        assert_eq!(rig.pane.writes(), expected);
        if uncertain {
            rig.pane.uncertain_enter.store(false, Ordering::SeqCst);
            rig.pane
                .edit_before_revision_check
                .store(true, Ordering::SeqCst);
            let second = recovery
                .check_with_submit(
                    observation(observed),
                    Some(&retry),
                    async |_| true,
                    async |_| Applied::Refused,
                )
                .await;
            assert_eq!(second, None);
            assert!(!rig.pane.edit_before_revision_check.load(Ordering::SeqCst));
            assert_eq!(rig.pane.writes(), expected);
            let row = rig
                .hub
                .pool
                .read_snapshot(async |tx| gobby_terminals::repository::get(tx, terminal).await)
                .await?
                .context("read the terminal latch")?;
            assert!(spawned_wake_pending(&row, &key));
        }
        assert!(rig.sent_at(session).await?.is_none());
        rig.pane
            .execute(
                "UPDATE agent_runs SET resume_metadata_json = $2 WHERE id = $1",
                &[&run, &json!({"execution_mode": "interactive"})],
            )
            .await;
        assert_eq!(
            rig.host()
                .submit_capacity(run, session, terminal, "interactive-capacity", &episode)
                .await,
            Applied::Refused
        );
        let (hand_started, terminal) = rig.seat(640).await?;
        assert_eq!(
            rig.host()
                .submit_capacity(run, hand_started, terminal, &key, &episode)
                .await,
            Applied::Refused
        );
        let interactive = ProviderObservation {
            seat: Seat::Interactive,
            ..observed
        };
        let mut recovery = Watchdog::new();
        assert_eq!(
            recovery
                .check_with_submit(
                    observation(interactive),
                    Some(&retry),
                    async |_| true,
                    async |action| {
                        assert!(matches!(
                            action,
                            Effect::Provider(ProviderAction::WaitForInteractiveComposer { .. })
                        ));
                        Applied::Acknowledged
                    }
                )
                .await,
            Some(Effect::Provider(
                ProviderAction::WaitForInteractiveComposer { error_line: 2 }
            ))
        );
        assert_eq!(rig.pane.writes(), expected);
    }
    Ok(())
}

#[tokio::test]
async fn a_spawned_wake_withholds_enter_when_the_turn_opens_after_paste() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, terminal) = spawned_seat_with_opaque_composer(&rig).await?;
    Pane::arm(&rig.pane.after_paste, Interrupt::Turn(Some(true)));

    assert_ne!(rig.dispatch(session).await?, delivered());
    let mut expected = blind_wipe_keys();
    expected.push((Kind::Text, WAKE_PROMPT.to_owned()));
    assert_eq!(rig.pane.writes(), expected);
    assert!(rig.sent_at(session).await?.is_none());

    rig.pane.fire(Interrupt::Turn(Some(false))).await;
    // Model recovered exact held-text evidence by restoring the pane's recorded text.
    let text = rig
        .pane
        .frame
        .lock()
        .unwrap()
        .clone()
        .context("held prompt")?;
    let key = terminal.to_string();
    let mut ledger = rig.pane.ledger.lock().await;
    ledger.release(&key);
    ledger.observe_write(
        &key,
        Origin::Daemon,
        &Step {
            kind: Kind::Text,
            payload: text,
            submit: false,
        },
        true,
        0.0,
    );
    drop(ledger);
    rig.pane.unreadable.store(false, Ordering::SeqCst);
    assert_eq!(rig.ledger(terminal).await, held_wake());
    assert_eq!(rig.dispatch(session).await?, delivered());
    expected.push((Kind::Key, "enter".into()));
    assert_eq!(
        rig.pane.writes(),
        expected,
        "the prompt is written only once"
    );
    assert!(rig.sent_at(session).await?.is_some());
    Ok(())
}

#[tokio::test]
async fn a_spawned_wake_restarts_a_wipe_after_a_definitely_unwritten_enter() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, _) = spawned_seat_with_opaque_composer(&rig).await?;
    Pane::arm(&rig.pane.after_paste, Interrupt::Turn(Some(true)));
    assert_ne!(rig.dispatch(session).await?, delivered());
    let mut expected = blind_wipe_keys();
    expected.push((Kind::Text, WAKE_PROMPT.to_owned()));
    assert_eq!(rig.pane.writes(), expected);

    rig.pane.fire(Interrupt::Turn(Some(false))).await;
    assert_eq!(rig.dispatch(session).await?, delivered());
    expected.extend(blind_wipe_keys());
    expected.extend(wake_typed());
    assert_eq!(rig.pane.writes(), expected);
    Ok(())
}

#[tokio::test]
async fn a_spawned_wake_restarts_after_an_uncertain_wipe_key() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, _) = spawned_seat_with_opaque_composer(&rig).await?;
    rig.pane.uncertain_delete.store(true, Ordering::SeqCst);
    assert_ne!(rig.dispatch(session).await?, delivered());
    let mut expected = vec![(Kind::Key, "insert".into()), (Kind::Key, "delete".into())];
    assert_eq!(rig.pane.writes(), expected);

    assert_eq!(rig.dispatch(session).await?, delivered());
    expected.extend(blind_wipe_keys());
    expected.extend(wake_typed());
    assert_eq!(rig.pane.writes(), expected);
    Ok(())
}

#[tokio::test]
async fn a_spawned_wake_quarantines_after_one_uncertain_enter_retry() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, _) = spawned_seat_with_opaque_composer(&rig).await?;
    rig.pane.uncertain_enter.store(true, Ordering::SeqCst);
    assert_ne!(rig.dispatch(session).await?, delivered());
    let mut attempt = blind_wipe_keys();
    attempt.extend(wake_typed());
    assert_eq!(rig.pane.writes(), attempt);

    assert_ne!(rig.dispatch_after_restart(session).await?, delivered());
    let mut two_attempts = attempt.clone();
    two_attempts.extend(attempt);
    assert_eq!(rig.pane.writes(), two_attempts);

    rig.pane.uncertain_enter.store(false, Ordering::SeqCst);
    assert_ne!(rig.dispatch_after_restart(session).await?, delivered());
    assert_eq!(rig.pane.writes(), two_attempts);
    assert_eq!(
        rig.attention(session)
            .await?
            .and_then(|(_, reason, _)| reason)
            .as_deref(),
        Some("wake_submit_uncertain")
    );
    assert!(rig.sent_at(session).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn a_spawned_wake_quarantines_when_human_activity_proof_is_lost() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, _) = spawned_seat_with_opaque_composer(&rig).await?;
    rig.pane.uncertain_enter.store(true, Ordering::SeqCst);
    assert_ne!(rig.dispatch(session).await?, delivered());
    let mut first_attempt = blind_wipe_keys();
    first_attempt.extend(wake_typed());
    assert_eq!(rig.pane.writes(), first_attempt);

    rig.pane.ledger.lock().await.await_subscription();
    assert_ne!(rig.dispatch_after_restart(session).await?, delivered());
    assert_eq!(rig.pane.writes(), first_attempt);
    assert_eq!(
        rig.attention(session)
            .await?
            .and_then(|(_, reason, _)| reason)
            .as_deref(),
        Some("wake_submit_uncertain")
    );
    Ok(())
}

#[tokio::test]
async fn an_authorized_composer_release_retires_quarantine_and_allows_the_next_wake() -> Result<()>
{
    use gobby_sessions::composer::{ComposerRelease, VerifiedComposerCaller};

    let rig = Rig::published(ComposerLedger::default()).await?;
    rig.publish()?;
    let (session, terminal) = spawned_seat_with_opaque_composer(&rig).await?;
    rig.pane.uncertain_enter.store(true, Ordering::SeqCst);
    assert_ne!(rig.dispatch(session).await?, delivered());
    let before = rig.pane.writes();
    // Even an edit that does not change the visible text invalidates retry proof.
    rig.pane.ledger.lock().await.observe_write(
        &terminal.to_string(),
        Origin::Operator,
        &Step {
            kind: Kind::Key,
            payload: "left".into(),
            submit: false,
        },
        true,
        1.0,
    );
    assert_ne!(rig.dispatch_after_restart(session).await?, delivered());
    assert_eq!(rig.pane.writes(), before);
    assert_eq!(
        rig.attention(session)
            .await?
            .and_then(|(_, reason, _)| reason)
            .as_deref(),
        Some("wake_submit_uncertain")
    );

    let slot = &rig.published.as_ref().context("published route")?.slot;
    let gate = crate::terminal_tools::target_gate::NativeTargetGate::new(
        Arc::clone(&rig.hub.pool),
        Arc::clone(slot),
    );
    assert!(gate.attach_ledger(Arc::clone(&rig.pane.ledger)));
    let caller = id(620);
    let principal = VerifiedComposerCaller {
        session: caller,
        project: PROJECT,
    };
    assert_eq!(
        gate.release_verified(
            &session.to_string(),
            Some(&caller.to_string()),
            Some(principal)
        )
        .await?,
        terminal.to_string()
    );
    assert!(
        rig.attention(session)
            .await?
            .and_then(|(state, _, _)| state)
            .is_none()
    );
    rig.pane.uncertain_enter.store(false, Ordering::SeqCst);
    rig.pane.unreadable.store(false, Ordering::SeqCst);
    assert_eq!(rig.dispatch(session).await?, delivered());
    let mut expected = before;
    expected.extend(wake_typed());
    assert_eq!(rig.pane.writes(), expected);
    Ok(())
}

#[tokio::test]
async fn a_spawned_wake_stops_wiping_when_approval_opens() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, _) = spawned_seat_with_opaque_composer(&rig).await?;
    Pane::arm(
        &rig.pane.after_first_delete,
        Interrupt::Status(session, "awaiting_approval"),
    );

    assert_ne!(rig.dispatch(session).await?, delivered());
    assert_eq!(
        rig.pane.writes(),
        [(Kind::Key, "insert".into()), (Kind::Key, "delete".into())]
    );
    assert!(rig.sent_at(session).await?.is_none());
    Ok(())
}

/// T5 with T11: a wake stranded between its text and its Enter is finished by Enter alone.
#[tokio::test]
async fn a_stranded_wake_is_finished_by_enter_alone() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, terminal) = rig.seat(70).await?;
    Pane::arm(&rig.pane.after_paste, Interrupt::BareShell);
    assert_eq!(
        rig.dispatch(session).await?,
        LiveWake::Indeterminate(WakeMethod::Terminal)
    );
    assert_eq!(rig.ledger(terminal).await, held_wake());
    *rig.pane.foreground.lock().unwrap() = ForegroundProcess::AgentCli;
    assert_eq!(rig.dispatch(session).await?, delivered());
    assert_eq!(
        rig.pane.writes(),
        wake_typed(),
        "the prompt is never typed twice"
    );
    Ok(())
}

/// T6: an operator draft between the activity read and the write refuses the write.
#[tokio::test]
async fn a_composer_change_before_the_write_refuses_it() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, terminal) = rig.seat(80).await?;
    Pane::arm(&rig.pane.on_foreground, Interrupt::Draft(terminal));
    assert_eq!(
        rig.dispatch(session).await?,
        skipped("composer_unconfirmed")
    );
    assert!(rig.pane.writes().is_empty());
    assert!(rig.sent_at(session).await?.is_none());
    Ok(())
}

/// T7: a text write that may have partly landed is indeterminate and keeps its ledger entry.
#[tokio::test]
async fn a_partial_write_is_indeterminate() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, terminal) = rig.seat(90).await?;
    rig.pane.uncertain_paste.store(true, Ordering::SeqCst);
    assert_eq!(
        rig.dispatch(session).await?,
        LiveWake::Indeterminate(WakeMethod::Terminal)
    );
    assert_eq!(rig.pane.kinds(), [Kind::Text]);
    assert_eq!(rig.ledger(terminal).await, held_wake());
    let unresolved: Value = rig
        .hub
        .pool
        .get()
        .await?
        .query_one(
            "SELECT unresolved_writes FROM terminals WHERE id = $1",
            &[&terminal],
        )
        .await?
        .get(0);
    assert_ne!(unresolved, json!({}), "the write latch is kept");
    assert!(rig.sent_at(session).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn wake_cannot_submit_or_repeat_text_after_an_uncertain_receipt_gap() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, terminal) = rig.seat(100).await?;
    rig.pane.uncertain_paste.store(true, Ordering::SeqCst);
    assert_eq!(
        rig.dispatch(session).await?,
        LiveWake::Indeterminate(WakeMethod::Terminal)
    );
    assert_eq!(rig.ledger(terminal).await, held_wake());
    rig.pane
        .ledger
        .lock()
        .await
        .block(&terminal.to_string(), BlockReason::Gap);
    rig.pane.uncertain_paste.store(false, Ordering::SeqCst);
    assert_eq!(
        rig.dispatch(session).await?,
        skipped("composer_unconfirmed")
    );
    assert_eq!(rig.pane.kinds(), [Kind::Text]);
    assert!(rig.sent_at(session).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn cancelled_wake_keeps_the_writer_until_an_uncertain_receipt_settles() -> Result<()> {
    let rig = Rig::published(ComposerLedger::default()).await?;
    rig.publish()?;
    let (session, terminal) = rig.seat(105).await?;
    let (text_written, written) = oneshot::channel();
    let (settle, wait_to_settle) = oneshot::channel();
    *rig.pane.paused_receipt.lock().unwrap() = Some(PausedReceipt {
        text_written,
        settle: wait_to_settle,
    });
    let mut wake = Box::pin(rig.dispatch(session));
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            written = written => written.expect("wake wrote the text"),
            result = &mut wake => panic!("wake returned before receipt settlement: {result:?}"),
        }
    })
    .await?;
    drop(wake);

    let published = rig.published.as_ref().context("a published rig")?;
    let mut competing = pin!(published.coordinator.lock_verified_submit_shared(terminal));
    assert!(
        poll_fn(|cx| Poll::Ready(competing.as_mut().poll(cx).is_pending())).await,
        "the cancelled wake must retain the terminal writer through receipt settlement"
    );
    settle.send(()).unwrap();
    drop(tokio::time::timeout(Duration::from_secs(5), competing).await?);

    assert_eq!(
        rig.ledger(terminal).await,
        ComposerRead::Blocked(BlockReason::Gap)
    );
    assert_eq!(
        rig.dispatch(session).await?,
        skipped("composer_unconfirmed")
    );
    assert_eq!(rig.pane.kinds(), [Kind::Text]);
    assert!(rig.sent_at(session).await?.is_none());
    Ok(())
}

/// T9: between the text and its Enter, each change refuses the Enter: no Enter is written,
/// the composer stays held and unsubmitted, and the wake is indeterminate.
#[tokio::test]
async fn a_change_between_text_and_enter_withholds_the_enter() -> Result<()> {
    let rig = Rig::new().await?;
    for (n, case) in [110_u128, 120, 130, 140].into_iter().zip(0..) {
        let (session, terminal) = rig.seat(n).await?;
        let interrupt = match case {
            0 => Interrupt::BareShell,
            1 => Interrupt::ReplacePane(terminal),
            2 => Interrupt::MailboxRead(session),
            _ => Interrupt::Status(session, "paused"),
        };
        *rig.pane.foreground.lock().unwrap() = ForegroundProcess::AgentCli;
        rig.pane.writes.lock().unwrap().clear();
        *rig.pane.frame.lock().unwrap() = None;
        Pane::arm(&rig.pane.after_paste, interrupt);
        assert_eq!(
            rig.dispatch(session).await?,
            LiveWake::Indeterminate(WakeMethod::Terminal),
            "case {case}"
        );
        assert_eq!(rig.pane.kinds(), [Kind::Text], "case {case}");
        assert_eq!(rig.ledger(terminal).await, held_wake(), "case {case}");
    }
    Ok(())
}

/// T9: a viewer's focus report issued between the text and its Enter waits for the wake's
/// lease, so the Enter lands on the focus read before the report and the report lands after.
#[tokio::test]
async fn a_focus_report_between_text_and_enter_waits_for_the_wake() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, terminal) = rig.seat(100).await?;
    rig.pane.focus(terminal, false).await;
    Pane::arm(&rig.pane.after_paste, Interrupt::HoldTurn);
    let mut wake = pin!(unconstrained(rig.dispatch(session)));
    until(
        "the wake pauses between its text and Enter",
        &rig.pane.turn_held,
        &mut wake,
    )
    .await?;
    assert_eq!(rig.pane.kinds(), [Kind::Text]);
    let mut report = pin!(unconstrained(rig.pane.focus(terminal, true)));
    assert!(
        pending(&mut report).await,
        "the focus report waits for the wake's lease"
    );
    rig.pane.turn_resumed.notify_one();
    assert_eq!(stage("the wake ends", wake).await??, delivered());
    stage("the focus report lands after the wake", report).await?;
    assert!(rig.pane.leases.focus_held(terminal).await);
    assert_eq!(rig.pane.kinds(), [Kind::Text, Kind::Key]);
    Ok(())
}

/// T10: at final admission before the text, a terminal rebound to another session or a
/// replaced pane refuses the write with nothing written. A same-fixture seat with no change
/// takes the wake, and each change is proved to have fired at the foreground read under the
/// lock before the refusal is checked.
#[tokio::test]
async fn a_rebinding_before_the_text_refuses_it() -> Result<()> {
    let rig = Rig::new().await?;
    let (control, _) = rig.seat(156).await?;
    assert_eq!(rig.dispatch(control).await?, delivered(), "control");
    rig.pane.writes.lock().unwrap().clear();

    let (session, terminal) = rig.seat(150).await?;
    let other = id(152);
    rig.hub.session(other, "idle", 0, "terminal", None).await?;
    Pane::arm(
        &rig.pane.on_foreground,
        Interrupt::Rebind {
            terminal,
            session: other,
        },
    );
    let answer = rig.dispatch(session).await?;
    assert!(
        rig.pane.on_foreground.lock().unwrap().is_none(),
        "the rebinding fired at final admission"
    );
    assert_eq!(answer, skipped("send_keys_target_unconfirmed"), "rebound");

    let (replaced, replaced_terminal) = rig.seat(154).await?;
    Pane::arm(
        &rig.pane.on_foreground,
        Interrupt::ReplacePane(replaced_terminal),
    );
    let answer = rig.dispatch(replaced).await?;
    assert!(
        rig.pane.on_foreground.lock().unwrap().is_none(),
        "the pane replacement fired at final admission"
    );
    assert_eq!(answer, skipped("send_keys_target_unconfirmed"), "replaced");
    assert!(rig.pane.writes().is_empty());
    Ok(())
}

/// T11: Enter alone finishes only this session's stranded wake on the same pane.
#[tokio::test]
async fn enter_alone_needs_the_same_session_and_pane() -> Result<()> {
    let rig = Rig::new().await?;

    // The pane was replaced after the text: the held wake belongs to the old pane.
    let (session, terminal) = rig.seat(160).await?;
    Pane::arm(&rig.pane.after_paste, Interrupt::BareShell);
    rig.dispatch(session).await?;
    *rig.pane.foreground.lock().unwrap() = ForegroundProcess::AgentCli;
    rig.pane.fire(Interrupt::ReplacePane(terminal)).await;
    assert_eq!(
        rig.dispatch(session).await?,
        skipped("composer_unconfirmed")
    );
    assert_eq!(rig.pane.kinds(), [Kind::Text]);

    // The terminal now serves another session: its held text is not that session's wake.
    let (first, shared) = rig.seat(170).await?;
    rig.pane.writes.lock().unwrap().clear();
    *rig.pane.frame.lock().unwrap() = None;
    Pane::arm(&rig.pane.after_paste, Interrupt::BareShell);
    rig.dispatch(first).await?;
    *rig.pane.foreground.lock().unwrap() = ForegroundProcess::AgentCli;
    let second = id(172);
    rig.hub
        .session(
            second,
            "idle",
            0,
            "terminal",
            Some(json!({ "gobby_terminal_id": shared.to_string() })),
        )
        .await?;
    rig.hub.message(second, None).await?;
    rig.pane
        .fire(Interrupt::Rebind {
            terminal: shared,
            session: second,
        })
        .await;
    assert_eq!(rig.dispatch(second).await?, skipped("composer_unconfirmed"));
    assert_eq!(
        rig.pane.kinds(),
        [Kind::Text],
        "no Enter for another session's text"
    );
    Ok(())
}

/// T12: every physical write is admitted by the guard, which reads the pane's foreground
/// once per write; a refused admission writes nothing.
#[tokio::test]
async fn every_write_passes_the_guard() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, _) = rig.seat(180).await?;
    assert_eq!(rig.dispatch(session).await?, delivered());
    assert_eq!(
        rig.pane.foreground_reads.load(Ordering::SeqCst),
        3,
        "the dispatcher's read, then one per text and Enter"
    );

    let (refused, _) = rig.seat(182).await?;
    rig.pane.writes.lock().unwrap().clear();
    rig.pane.foreground_reads.store(0, Ordering::SeqCst);
    Pane::arm(&rig.pane.on_foreground, Interrupt::MailboxRead(refused));
    assert_eq!(
        rig.dispatch(refused).await?,
        LiveWake::Deferred(Some(WakeMethod::Terminal), "mailbox_read")
    );
    assert!(rig.pane.writes().is_empty());
    assert_eq!(
        rig.pane.foreground_reads.load(Ordering::SeqCst),
        1,
        "the guard refused at final admission before its own foreground read"
    );
    Ok(())
}

/// T13: the guard reads state without a reconcile: a session that turns active between
/// the text and Enter stays active, takes no Enter, and the wake is indeterminate. The guard
/// writes nothing to the row: no idling, no compare-and-set of its update or activity time,
/// and no status effect, though its turn reads a settled transcript an idle-prompt reconcile
/// would idle.
#[tokio::test]
async fn the_guard_reads_state_without_a_reconcile() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, terminal) = rig.seat(190).await?;
    claude(&rig, session).await?;
    let (_, updated_at, last_activity) = rig.row(session).await?;
    rig.hub.sent.take();
    Pane::arm(&rig.pane.after_paste, Interrupt::Status(session, "active"));
    assert_eq!(
        rig.dispatch(session).await?,
        LiveWake::Indeterminate(WakeMethod::Terminal)
    );
    assert_eq!(rig.pane.kinds(), [Kind::Text], "no Enter");
    assert_eq!(rig.ledger(terminal).await, held_wake());
    assert_eq!(
        rig.row(session).await?,
        ("active".to_owned(), updated_at, last_activity),
        "the row is exactly as the change left it"
    );
    assert!(rig.hub.sent.take().is_empty(), "no status effect");
    Ok(())
}

/// A source whose settled turn the idle-prompt reconcile would idle.
async fn claude(rig: &Rig, session: Uuid) -> Result<()> {
    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET source = 'claude' WHERE id = $1",
            &[&session],
        )
        .await?;
    Ok(())
}

/// The wake host, with a witness signalled when a dispatch enters `lock_terminal`: after its
/// pre-lock read, before it waits on the terminal's lease.
struct LockWitness<'h> {
    host: &'h NativeAttentionHost,
    entered: Notify,
}

impl AttentionHost for LockWitness<'_> {
    fn response_terminal<'a>(
        &'a self,
        entry: &'a AttentionState,
        caller: &'a Caller,
    ) -> BoxFut<'a, Result<Box<dyn ResponseTerminal + 'a>, ResponseTargetError>> {
        self.host.response_terminal(entry, caller)
    }

    fn wake_state(&self, session: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        self.host.wake_state(session)
    }

    fn read_state(&self, session: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        self.host.read_state(session)
    }

    fn lock_terminal<'a>(
        &'a self,
        terminal_id: &'a str,
    ) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>> {
        self.entered.notify_one();
        self.host.lock_terminal(terminal_id)
    }

    fn node_composer<'a>(
        &'a self,
        terminal_id: &'a str,
        machine_id: &'a str,
    ) -> BoxFut<'a, NodeComposer> {
        self.host.node_composer(terminal_id, machine_id)
    }

    fn wake_sdk<'a>(&'a self, session: Uuid, prompt: &'a str) -> BoxFut<'a, WakeEffect> {
        self.host.wake_sdk(session, prompt)
    }

    fn record_wake(&self, session: Uuid, sent_at: DateTime<Utc>) -> BoxFut<'_, ()> {
        self.host.record_wake(session, sent_at)
    }
}

/// T14: both reads after the terminal lock are read-only: a session that turns active under
/// the hold is refused as active and stays active, with no reconcile probe and no write.
#[tokio::test]
async fn reads_under_the_terminal_lock_are_read_only() -> Result<()> {
    let rig = Rig::new().await?;
    let dispatcher = LiveWakeDispatcher::default();

    // Active before the first read under the lock: the lock is held while the row changes.
    let (first, terminal) = rig.seat(200).await?;
    claude(&rig, first).await?;
    let lease = rig
        .hub
        .host
        .terminal
        .as_ref()
        .context("the rig has terminal services")?
        .route
        .resolve()
        .context("the rig publishes its route")?
        .coordinator
        .lock_verified_submit_shared(terminal)
        .await;
    let witness = LockWitness {
        host: &rig.hub.host,
        entered: Notify::new(),
    };
    let request = WakeRequest {
        session: first,
        prompt: WAKE_PROMPT,
        require_unread: true,
        bypass_debounce: true,
        expected_terminal: None,
    };
    let (answer, entered) = tokio::join!(
        dispatcher.dispatch(&witness, &NativeWebChatWake, request),
        async {
            // The pre-lock read is done once the dispatch enters the lock, which `lease` holds.
            let entered =
                tokio::time::timeout(Duration::from_secs(30), witness.entered.notified()).await;
            rig.pane.fire(Interrupt::Status(first, "active")).await;
            drop(lease);
            entered
        }
    );
    assert_eq!(
        answer?,
        LiveWake::Deferred(Some(WakeMethod::NextCallContext), "session_active")
    );
    entered.context("the dispatch entered the terminal lock")?;
    assert_eq!(rig.status(first).await?, "active");
    assert_eq!(rig.pane.turn_reads.load(Ordering::SeqCst), 0);

    // Active during the activity read: the read before the foreground refuses it.
    let (second, _) = rig.seat(210).await?;
    claude(&rig, second).await?;
    Pane::arm(&rig.pane.on_turn, Interrupt::Status(second, "active"));
    assert_eq!(
        rig.dispatch_with(&dispatcher, second, None).await?,
        LiveWake::Deferred(Some(WakeMethod::NextCallContext), "session_active")
    );
    assert_eq!(rig.status(second).await?, "active");
    assert_eq!(rig.pane.turn_reads.load(Ordering::SeqCst), 1);
    assert!(rig.pane.writes().is_empty());
    Ok(())
}

/// T15: a blocked composer raises the seat's composer_blocked item and a clear composer
/// retires it; a spawned seat raises none (Python's composer_attention.py:34-80).
#[tokio::test]
async fn a_blocked_composer_raises_and_retires_its_attention_item() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, terminal) = rig.seat(220).await?;
    rig.pane
        .ledger
        .lock()
        .await
        .block(&terminal.to_string(), BlockReason::Gap);
    assert_eq!(
        rig.dispatch(session).await?,
        skipped("composer_unconfirmed")
    );
    assert_eq!(
        rig.attention(session).await?,
        Some((
            Some("blocked".to_owned()),
            Some("composer_blocked".to_owned()),
            Some("composer_blocked:gap".to_owned()),
        ))
    );
    rig.pane.ledger.lock().await.release(&terminal.to_string());
    assert_eq!(rig.dispatch(session).await?, delivered());
    let retired = rig.attention(session).await?;
    assert!(
        retired.as_ref().is_none_or(|(state, _, _)| state.is_none()),
        "{retired:?}"
    );

    let (spawned, spawned_terminal) = rig.seat_at(230, 1).await?;
    rig.pane
        .ledger
        .lock()
        .await
        .block(&spawned_terminal.to_string(), BlockReason::Gap);
    assert_eq!(
        rig.dispatch(spawned).await?,
        skipped("composer_unconfirmed")
    );
    assert_eq!(rig.attention(spawned).await?, None);
    Ok(())
}

/// A rig whose same-fixture control seat `n` took the wake, its writes then cleared.
async fn controlled_rig(n: u128) -> Result<Rig> {
    let rig = Rig::new().await?;
    let (control, _) = rig.seat(n).await?;
    assert_eq!(rig.dispatch(control).await?, delivered(), "control");
    rig.pane.writes.lock().unwrap().clear();
    Ok(rig)
}

/// T16, case 1: write authority is the binding itself. A terminal the session's context names,
/// with no session bound to the row, is no route: the depth-0 wake fails as
/// `no_live_wake_channel` (Python's no-binding branch, events/wake.py:645-650) and nothing is
/// written. A same-fixture bound seat takes the wake.
#[tokio::test]
async fn a_context_named_unbound_terminal_takes_no_route_or_write() -> Result<()> {
    let rig = controlled_rig(400).await?;
    let (session, terminal) = rig.seat(402).await?;
    rig.pane.fire(Interrupt::Unbind(terminal)).await;
    assert_eq!(
        rig.dispatch(session).await?,
        LiveWake::Failed(None, "no_live_wake_channel")
    );
    assert!(rig.pane.writes().is_empty(), "{:?}", rig.pane.writes());
    Ok(())
}

/// T16, case 2: a terminal unbound at final admission, after the dispatcher's own reads, is
/// refused the text with nothing written; the unbinding is proved to have fired first.
#[tokio::test]
async fn an_unbinding_before_the_text_refuses_it() -> Result<()> {
    let rig = controlled_rig(404).await?;
    let (session, terminal) = rig.seat(406).await?;
    Pane::arm(&rig.pane.on_foreground, Interrupt::Unbind(terminal));
    let answer = rig.dispatch(session).await?;
    assert!(
        rig.pane.on_foreground.lock().unwrap().is_none(),
        "the unbinding fired at final admission"
    );
    assert_eq!(answer, skipped("send_keys_target_unconfirmed"));
    assert!(rig.pane.writes().is_empty(), "{:?}", rig.pane.writes());
    Ok(())
}

/// T16, case 3: a terminal unbound between the text and its Enter takes no Enter.
#[tokio::test]
async fn an_unbinding_before_the_enter_withholds_it() -> Result<()> {
    let rig = controlled_rig(408).await?;
    let (session, terminal) = rig.seat(410).await?;
    Pane::arm(&rig.pane.after_paste, Interrupt::Unbind(terminal));
    assert_eq!(
        rig.dispatch(session).await?,
        LiveWake::Indeterminate(WakeMethod::Terminal)
    );
    assert!(rig.pane.after_paste.lock().unwrap().is_none());
    assert_eq!(rig.pane.kinds(), [Kind::Text], "no Enter");
    assert_eq!(rig.ledger(terminal).await, held_wake());
    Ok(())
}

/// T17: a focus release replays a withheld wake only into the pane it was withheld from. The
/// pane is replaced by `replace` under the same terminal id before focus is lost, so the
/// release writes nothing, records no wake, and a second release types nothing. The mail stays
/// unread and the session stays bound, so only the pane's identity refuses; an ordinary wake
/// afterwards reaches the new pane. A same-fixture held wake on an unchanged pane replays once.
async fn a_release_skips_a_pane_replaced_by(replace: fn(Uuid) -> Interrupt) -> Result<()> {
    let rig = Rig::new().await?;
    let dispatcher = LiveWakeDispatcher::default();

    let (control, control_terminal) = rig.seat(420).await?;
    rig.pane.focus(control_terminal, true).await;
    assert_eq!(
        rig.dispatch_with(&dispatcher, control, None).await?,
        skipped("pane_focused")
    );
    rig.pane.focus(control_terminal, false).await;
    rig.release(&dispatcher, control_terminal).await;
    assert_eq!(rig.pane.writes(), wake_typed(), "control");
    rig.pane.writes.lock().unwrap().clear();

    let (session, terminal) = rig.seat(422).await?;
    rig.pane.focus(terminal, true).await;
    assert_eq!(
        rig.dispatch_with(&dispatcher, session, None).await?,
        skipped("pane_focused")
    );
    rig.pane.fire(replace(terminal)).await;
    rig.pane.focus(terminal, false).await;
    rig.release(&dispatcher, terminal).await;
    assert!(rig.pane.writes().is_empty(), "{:?}", rig.pane.writes());
    assert!(rig.sent_at(session).await?.is_none());
    rig.release(&dispatcher, terminal).await;
    assert!(rig.pane.writes().is_empty(), "second release");

    assert_eq!(
        rig.dispatch_with(&dispatcher, session, None).await?,
        delivered(),
        "an ordinary wake reaches the new pane"
    );
    Ok(())
}

/// T17, case 1: a new attempt of the terminal.
#[tokio::test]
async fn a_release_skips_a_new_attempt() -> Result<()> {
    a_release_skips_a_pane_replaced_by(Interrupt::ReplacePane).await?;
    Ok(())
}

/// T17, case 2: a new process in the same attempt.
#[tokio::test]
async fn a_release_skips_a_new_process() -> Result<()> {
    a_release_skips_a_pane_replaced_by(Interrupt::NewProcess).await?;
    Ok(())
}

/// T17, case 3: a new host locator in the same attempt.
#[tokio::test]
async fn a_release_skips_a_new_locator() -> Result<()> {
    a_release_skips_a_pane_replaced_by(Interrupt::MoveLocator).await?;
    Ok(())
}

/// T18, before the text: each write needs a fresh reading of no open turn. The turn reads
/// `turn` from the dispatcher's foreground read on (after its activity read saw it settled,
/// before the text), so the text is refused with nothing written. The change is proved to have
/// fired in that phase, and a same-fixture seat with a settled turn takes the wake.
async fn a_turn_change_before_the_text_refuses_it(turn: Option<bool>) -> Result<()> {
    let rig = controlled_rig(450).await?;
    let (session, _) = rig.seat(452).await?;
    Pane::arm(&rig.pane.on_foreground, Interrupt::Turn(turn));
    let answer = rig.dispatch(session).await?;
    assert!(
        rig.pane.on_foreground.lock().unwrap().is_none(),
        "the change fired before the text"
    );
    assert_eq!(answer, skipped("composer_unconfirmed"));
    assert!(rig.pane.writes().is_empty(), "{:?}", rig.pane.writes());
    Ok(())
}

/// T18, before the Enter: the turn reads `turn` from just after the text, so the Enter is
/// withheld and the text stays held.
async fn a_turn_change_before_the_enter_withholds_it(turn: Option<bool>) -> Result<()> {
    let rig = controlled_rig(460).await?;
    let (session, terminal) = rig.seat(462).await?;
    Pane::arm(&rig.pane.after_paste, Interrupt::Turn(turn));
    assert_eq!(
        rig.dispatch(session).await?,
        LiveWake::Indeterminate(WakeMethod::Terminal)
    );
    assert!(
        rig.pane.after_paste.lock().unwrap().is_none(),
        "the change fired after the text"
    );
    assert_eq!(rig.pane.kinds(), [Kind::Text], "no Enter");
    assert_eq!(rig.ledger(terminal).await, held_wake());
    Ok(())
}

/// T18, case 1: a turn opens before the text.
#[tokio::test]
async fn an_opened_turn_refuses_the_text() -> Result<()> {
    a_turn_change_before_the_text_refuses_it(Some(true)).await?;
    Ok(())
}

/// T18, case 2: the transcript turns unreadable before the text.
#[tokio::test]
async fn an_unreadable_turn_refuses_the_text() -> Result<()> {
    a_turn_change_before_the_text_refuses_it(None).await?;
    Ok(())
}

/// T18, case 3: a turn opens between the text and its Enter.
#[tokio::test]
async fn an_opened_turn_withholds_the_enter() -> Result<()> {
    a_turn_change_before_the_enter_withholds_it(Some(true)).await?;
    Ok(())
}

/// T18, case 4: the transcript turns unreadable between the text and its Enter.
#[tokio::test]
async fn an_unreadable_turn_withholds_the_enter() -> Result<()> {
    a_turn_change_before_the_enter_withholds_it(None).await?;
    Ok(())
}

/// How long one stage of an overlap may take before the test names it as stalled.
const STAGE: Duration = Duration::from_secs(10);

/// Polls `fut` once and reports whether it is still waiting. Wrapped in `unconstrained`, an
/// uncontended lock in it cannot yield for budget, so one poll runs it to its first contended
/// wait: a release drains its holds and queues at the dispatcher's session lock, and a focus
/// report queues at the terminal lock.
async fn pending<F: Future + Unpin>(fut: &mut F) -> bool {
    poll_fn(|cx| Poll::Ready(Pin::new(&mut *fut).poll(cx).is_pending())).await
}

/// Drives `fut` to its end within one bounded stage named `stage`.
async fn stage<F: Future + Unpin>(stage: &str, fut: F) -> Result<F::Output> {
    tokio::time::timeout(STAGE, fut)
        .await
        .with_context(|| format!("stalled: {stage}"))
}

/// Drives `fut` until `signal` fires, within one bounded stage named `stage`; `fut` ending
/// first fails the stage.
async fn until<F>(stage: &str, signal: &Notify, fut: &mut F) -> Result<()>
where
    F: Future + Unpin,
    F::Output: std::fmt::Debug,
{
    let reached = async {
        tokio::select! {
            biased;
            () = signal.notified() => Ok(()),
            out = fut => Err(anyhow::anyhow!("{stage}: ended first with {out:?}")),
        }
    };
    tokio::time::timeout(STAGE, reached)
        .await
        .with_context(|| format!("stalled: {stage}"))?
}

/// Withholds a wake of `session` from its focused `terminal`.
async fn withhold(rig: &Rig, dispatcher: &LiveWakeDispatcher, session: Uuid) -> Result<()> {
    assert_eq!(
        rig.dispatch_with(dispatcher, session, None).await?,
        skipped("pane_focused"),
        "the focused pane withholds the wake"
    );
    Ok(())
}

/// T19: a replay withheld again keeps the pane its wake was first withheld from. A control seat
/// shows the replay is held again: with its pane unchanged, the next release delivers once.
/// Once the pane is replaced, the next release writes nothing; an ordinary wake then reaches
/// the new pane.
#[tokio::test]
async fn a_replay_held_again_keeps_its_original_pane() -> Result<()> {
    let rig = Rig::new().await?;
    let dispatcher = LiveWakeDispatcher::default();

    let (control, control_terminal) = rig.seat(502).await?;
    rig.pane.focus(control_terminal, true).await;
    withhold(&rig, &dispatcher, control).await?;
    rig.release(&dispatcher, control_terminal).await;
    rig.pane.focus(control_terminal, false).await;
    rig.release(&dispatcher, control_terminal).await;
    assert_eq!(rig.pane.writes(), wake_typed(), "control");
    rig.pane.writes.lock().unwrap().clear();

    let (session, terminal) = rig.seat(500).await?;
    rig.pane.focus(terminal, true).await;
    withhold(&rig, &dispatcher, session).await?;
    // Released while the viewer still focuses the pane: the replay is withheld again.
    rig.release(&dispatcher, terminal).await;
    rig.pane.fire(Interrupt::ReplacePane(terminal)).await;
    rig.pane.focus(terminal, false).await;
    rig.release(&dispatcher, terminal).await;
    assert!(rig.pane.writes().is_empty(), "{:?}", rig.pane.writes());

    assert_eq!(
        rig.dispatch_with(&dispatcher, session, None).await?,
        delivered(),
        "an ordinary wake reaches the new pane"
    );
    Ok(())
}

/// T20: an ordinary wake held while a release is queued keeps its own pane. A wake withheld
/// from the old pane is released while an ordinary wake to the replaced pane holds the session
/// lock, paused at its turn read; that wake is then withheld too. Once focus is lost, the
/// release replays the ordinary wake into its own pane exactly once.
#[tokio::test]
async fn an_ordinary_wake_held_during_a_release_keeps_its_own_pane() -> Result<()> {
    let rig = Rig::new().await?;
    let dispatcher = LiveWakeDispatcher::default();
    let (session, terminal) = rig.seat(510).await?;
    rig.pane.focus(terminal, true).await;
    withhold(&rig, &dispatcher, session).await?;
    rig.pane.fire(Interrupt::ReplacePane(terminal)).await;

    rig.pane.hold_turn.store(true, Ordering::SeqCst);
    let mut ordinary = pin!(unconstrained(rig.dispatch_with(&dispatcher, session, None)));
    until(
        "the ordinary wake pauses at its turn read",
        &rig.pane.turn_held,
        &mut ordinary,
    )
    .await?;
    let mut release = pin!(unconstrained(rig.release(&dispatcher, terminal)));
    anyhow::ensure!(
        pending(&mut release).await,
        "the release drains the withheld wake and queues behind the ordinary wake"
    );
    rig.pane.turn_resumed.notify_one();
    let ordinary = stage("the ordinary wake ends", &mut ordinary).await?;
    assert_eq!(ordinary?, skipped("pane_focused"), "the ordinary wake");
    stage("the release ends", &mut release).await?;
    assert!(rig.pane.writes().is_empty(), "{:?}", rig.pane.writes());

    rig.pane.focus(terminal, false).await;
    rig.release(&dispatcher, terminal).await;
    assert_eq!(
        rig.pane.writes(),
        wake_typed(),
        "the ordinary wake replays into its own pane"
    );
    Ok(())
}

/// T21: a second release for the same terminal and session keeps its own withheld pane. An
/// ordinary wake, paused at its turn read, is withheld again after a first release drains the
/// original hold and queues behind it; focus loss queues behind the same terminal lock. The
/// first replay then holds the session lock, paused at its turn read, while a second release
/// drains the wake withheld again and queues behind it, and the pane is replaced. Neither
/// replay writes into the new pane, as the end of the first replay leaves the second its own
/// identity; an ordinary wake then reaches the new pane.
#[tokio::test]
async fn a_second_release_keeps_its_own_withheld_pane() -> Result<()> {
    let rig = Rig::new().await?;
    let dispatcher = LiveWakeDispatcher::default();
    let (session, terminal) = rig.seat(520).await?;
    rig.pane.focus(terminal, true).await;
    withhold(&rig, &dispatcher, session).await?;

    rig.pane.hold_turn.store(true, Ordering::SeqCst);
    let mut ordinary = pin!(unconstrained(rig.dispatch_with(&dispatcher, session, None)));
    until(
        "the ordinary wake pauses at its turn read",
        &rig.pane.turn_held,
        &mut ordinary,
    )
    .await?;
    // The next turn read is the first replay's.
    rig.pane.hold_turn.store(true, Ordering::SeqCst);
    let mut first = pin!(unconstrained(rig.release(&dispatcher, terminal)));
    anyhow::ensure!(
        pending(&mut first).await,
        "the first release drains the withheld wake and queues behind the ordinary wake"
    );
    // A focus report takes the terminal lock the paused wake holds, so it is applied only
    // after that wake has been withheld again.
    let mut unfocus = pin!(unconstrained(rig.pane.focus(terminal, false)));
    anyhow::ensure!(
        pending(&mut unfocus).await,
        "focus loss queues behind the ordinary wake's terminal lock"
    );
    rig.pane.turn_resumed.notify_one();
    let ordinary = stage("the ordinary wake ends", &mut ordinary).await?;
    assert_eq!(ordinary?, skipped("pane_focused"), "the ordinary wake");
    stage("focus is lost", &mut unfocus).await?;
    until(
        "the first replay pauses at its turn read",
        &rig.pane.turn_held,
        &mut first,
    )
    .await?;
    let mut second = pin!(unconstrained(rig.release(&dispatcher, terminal)));
    anyhow::ensure!(
        pending(&mut second).await,
        "the second release drains the wake withheld again and queues behind the first replay"
    );
    rig.pane.fire(Interrupt::ReplacePane(terminal)).await;
    rig.pane.turn_resumed.notify_one();
    stage("the first release ends", &mut first).await?;
    stage("the second release ends", &mut second).await?;
    assert!(rig.pane.writes().is_empty(), "{:?}", rig.pane.writes());

    assert_eq!(
        rig.dispatch_with(&dispatcher, session, None).await?,
        delivered(),
        "an ordinary wake reaches the new pane"
    );
    Ok(())
}

/// When the restart left a session active: an hour before the test's horizon.
fn before_restart() -> DateTime<Utc> {
    Utc::now() - TimeDelta::hours(1)
}

/// Session `n` on its own terminal, made active at `since` with source `source`.
async fn active_seat(rig: &Rig, n: u128, source: &str, since: DateTime<Utc>) -> Result<Uuid> {
    let (session, _) = rig.seat(n).await?;
    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET status = 'active', source = $2, updated_at = $3,
                 last_activity = $3
             WHERE id = $1",
            &[&session, &source, &since],
        )
        .await?;
    Ok(session)
}

/// Arms round 1 with a horizon of now and `excluded`.
async fn arm(rig: &Rig, excluded: &[Uuid]) -> Result<()> {
    let policy = rig.hub.host.restart_policy();
    policy.begin_round(1).await;
    let excluded: HashSet<String> = excluded.iter().map(Uuid::to_string).collect();
    anyhow::ensure!(
        policy.arm(1, Utc::now().timestamp_millis(), excluded).await,
        "round 1 arms"
    );
    Ok(())
}

/// The status the pre-lock wake read leaves the session in.
async fn reconciled(rig: &Rig, session: Uuid) -> Result<String> {
    Ok(rig.hub.state(session).await?.status)
}

/// A source outside Python's TURN_SETTLED_SOURCES (transcript_cursor.py:59), so only the
/// restart reconcile can idle it.
const UNSETTLED: &str = "droid";

/// R1: the restart reconcile idles a pre-horizon active terminal row only while armed, after
/// two agreeing activity reads; a draft composer does not stop it.
#[tokio::test]
async fn the_restart_reconcile_idles_only_while_armed() -> Result<()> {
    let rig = Rig::new().await?;
    let session = active_seat(&rig, 300, UNSETTLED, before_restart()).await?;
    rig.pane.fire(Interrupt::Draft(id(301))).await;
    assert_eq!(reconciled(&rig, session).await?, "active", "unarmed");
    assert_eq!(rig.pane.turn_reads.load(Ordering::SeqCst), 0);
    arm(&rig, &[]).await?;
    assert_eq!(reconciled(&rig, session).await?, "idle", "armed");
    assert_eq!(rig.pane.turn_reads.load(Ordering::SeqCst), 2);
    Ok(())
}

/// R2: armed, the restart reconcile never idles an excluded session, a row touched after the
/// horizon, or a session with no terminal. A qualifying row beside them is idled.
#[tokio::test]
async fn the_restart_reconcile_honours_its_exclusions() -> Result<()> {
    let rig = Rig::new().await?;
    let qualifying = active_seat(&rig, 310, UNSETTLED, before_restart()).await?;
    let excluded = active_seat(&rig, 312, UNSETTLED, before_restart()).await?;
    let late = active_seat(&rig, 314, UNSETTLED, before_restart()).await?;
    let web = id(316);
    rig.hub.session(web, "active", 0, "web_chat", None).await?;
    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET source = $2, updated_at = $3, last_activity = $3
             WHERE id = $1",
            &[&web, &UNSETTLED, &before_restart()],
        )
        .await?;
    arm(&rig, &[excluded]).await?;
    rig.hub
        .pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET last_activity = now() + INTERVAL '1 minute' WHERE id = $1",
            &[&late],
        )
        .await?;
    for session in [excluded, late, web] {
        assert_eq!(reconciled(&rig, session).await?, "active", "{session}");
    }
    assert_eq!(reconciled(&rig, qualifying).await?, "idle");
    Ok(())
}

/// R3: a row whose update moved between the activity reads and the write stays active.
#[tokio::test]
async fn a_row_that_moves_under_the_reconcile_stays_active() -> Result<()> {
    let rig = Rig::new().await?;
    let control = active_seat(&rig, 320, UNSETTLED, before_restart()).await?;
    let moved = active_seat(&rig, 322, UNSETTLED, before_restart()).await?;
    arm(&rig, &[]).await?;
    assert_eq!(reconciled(&rig, control).await?, "idle");
    Pane::arm(&rig.pane.on_turn, Interrupt::Touch(moved));
    assert_eq!(reconciled(&rig, moved).await?, "active");
    Ok(())
}

/// R7: a round 1 restart reconcile that probed before round 2 began does not write when it
/// reaches its commit afterwards; the row stays active.
#[tokio::test]
async fn an_in_flight_reconcile_does_not_write_across_a_new_round() -> Result<()> {
    let rig = Rig::new().await?;
    let control = active_seat(&rig, 324, UNSETTLED, before_restart()).await?;
    let in_flight = active_seat(&rig, 326, UNSETTLED, before_restart()).await?;
    arm(&rig, &[]).await?;
    assert_eq!(reconciled(&rig, control).await?, "idle");
    rig.pane.hold_turn.store(true, Ordering::SeqCst);
    let new_round = async {
        rig.pane.turn_held.notified().await;
        rig.hub.host.restart_policy().begin_round(2).await;
        rig.pane.turn_resumed.notify_one();
    };
    let (status, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(reconciled(&rig, in_flight), new_round)
    })
    .await
    .context("the reconcile reached its turn read")?;
    assert_eq!(status?, "active");
    assert_eq!(
        reconciled(&rig, in_flight).await?,
        "active",
        "round 2 is unarmed"
    );
    Ok(())
}

/// R4: unarmed, the idle-prompt reconcile idles a settled-source row whose two reads show no
/// turn and an empty composer. A draft, a turn in flight or an unsettled source keeps the row
/// active, and an unsettled source is never probed.
#[tokio::test]
async fn the_idle_prompt_reconcile_idles_a_settled_turn() -> Result<()> {
    let rig = Rig::new().await?;
    let settled = active_seat(&rig, 330, "claude", Utc::now()).await?;
    assert_eq!(reconciled(&rig, settled).await?, "idle");

    let drafted = active_seat(&rig, 332, "claude", Utc::now()).await?;
    rig.pane.fire(Interrupt::Draft(id(333))).await;
    assert_eq!(reconciled(&rig, drafted).await?, "active");

    let working = active_seat(&rig, 334, "claude", Utc::now()).await?;
    *rig.pane.turn.lock().unwrap() = Some(true);
    assert_eq!(reconciled(&rig, working).await?, "active");
    *rig.pane.turn.lock().unwrap() = Some(false);

    let unsettled = active_seat(&rig, 336, UNSETTLED, Utc::now()).await?;
    let reads = rig.pane.turn_reads.load(Ordering::SeqCst);
    assert_eq!(reconciled(&rig, unsettled).await?, "active");
    assert_eq!(rig.pane.turn_reads.load(Ordering::SeqCst), reads);
    Ok(())
}

fn hold(rig: &Rig, session: Uuid) {
    rig.hub
        .host
        .hold_turn_end_idle(HashSet::from([session.to_string()]));
}

/// D-R3-24, D-R3-27: every wake of a held session leaves its row active and its message
/// queued, while a session beside it is idled and woken.
#[tokio::test]
async fn a_held_session_stays_active_and_keeps_its_message() -> Result<()> {
    let rig = Rig::new().await?;
    let held = active_seat(&rig, 350, "claude", Utc::now()).await?;
    let other = active_seat(&rig, 352, "claude", Utc::now()).await?;
    hold(&rig, held);
    for wake in ["first", "later"] {
        assert_eq!(
            rig.dispatch(held).await?,
            LiveWake::Deferred(Some(WakeMethod::NextCallContext), "session_active"),
            "{wake} wake"
        );
    }
    assert_eq!(rig.status(held).await?, "active");
    assert!(rig.pane.writes().is_empty());
    let queued: i64 = rig
        .hub
        .pool
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM inter_session_messages
             WHERE to_session = $1 AND delivered_at IS NULL",
            &[&held],
        )
        .await?
        .get(0);
    assert_eq!(queued, 1);

    assert_eq!(rig.dispatch(other).await?, delivered());
    assert_eq!(rig.status(other).await?, "idle");
    Ok(())
}

/// D-R3-27: the hold withholds only the inferred idling. A held session whose hook committed
/// its turn end is woken as usual.
#[tokio::test]
async fn a_held_session_with_a_committed_turn_end_is_woken() -> Result<()> {
    let rig = Rig::new().await?;
    let (session, _) = rig.seat(354).await?;
    hold(&rig, session);
    assert_eq!(rig.dispatch(session).await?, delivered());
    Ok(())
}

/// R5: each idling sends exactly one idle status effect; a refused reconcile sends none.
#[tokio::test]
async fn each_idling_sends_one_status_effect() -> Result<()> {
    let rig = Rig::new().await?;
    let settled = active_seat(&rig, 340, "claude", Utc::now()).await?;
    assert_eq!(reconciled(&rig, settled).await?, "idle");
    let effects = rig.hub.sent.take();
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].session_id, settled);
    let transition = effects[0].transition.as_ref().context("a transition")?;
    assert_eq!(transition.status, "idle");

    let drafted = active_seat(&rig, 342, "claude", Utc::now()).await?;
    rig.pane.fire(Interrupt::Draft(id(343))).await;
    assert_eq!(reconciled(&rig, drafted).await?, "active");
    assert!(rig.hub.sent.take().is_empty());
    Ok(())
}

/// Waits a bounded time for the pane to have taken `count` writes.
async fn written(rig: &Rig, count: usize) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while rig.pane.writes().len() < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the pane took the replayed wake")
}

/// Waits a bounded time for the session's `live_wake_sent_at`, which a released wake stamps on
/// its own task after its last pane write.
async fn stamped(rig: &Rig, session: Uuid) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while rig.sent_at(session).await?.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    })
    .await
    .context("the replayed wake stamped its session")?
}

/// C7: a host built as serve builds it writes nothing while no route is published, then
/// delivers through the published coordinator, on a lease that owns its share of it.
#[tokio::test]
async fn a_serve_built_host_writes_only_through_a_published_route() -> Result<()> {
    let rig = Rig::published(ComposerLedger::default()).await?;
    let (session, _terminal) = rig.seat(400).await?;

    assert_eq!(
        rig.dispatch(session).await?,
        skipped("send_keys_target_unconfirmed")
    );
    assert!(rig.pane.writes().is_empty(), "no route, no write");

    rig.publish()?;
    assert_eq!(rig.dispatch(session).await?, delivered());
    assert_eq!(rig.pane.writes(), wake_typed());
    assert!(rig.sent_at(session).await?.is_some());
    Ok(())
}

/// C8: the focus observer the slot installs releases a held wake when the published registry
/// reports the last viewer gone, with no direct release call. A second focused viewer keeps the
/// hold until it leaves too.
#[tokio::test]
async fn focus_loss_on_the_published_registry_replays_the_held_wake() -> Result<()> {
    let rig = Rig::published(ComposerLedger::default()).await?;
    rig.publish()?;
    let published = rig.published.as_ref().context("a published rig")?;
    let dispatcher = &published.dispatcher;
    let (session, terminal) = rig.seat(410).await?;
    let web = Requester {
        connection: Uuid::new_v4(),
        caller: Uuid::new_v4(),
    };
    let second = rig
        .pane
        .leases
        .attach(terminal, web, Viewer::Web, Backend::Native)
        .await?;
    rig.pane.leases.set_focus(second, web, true).await?;
    rig.pane.focus(terminal, true).await;

    assert_eq!(
        rig.dispatch_with(dispatcher, session, None).await?,
        skipped("pane_focused")
    );
    let releases = Arc::new(AtomicUsize::new(0));
    let production = focus_observer(
        Arc::downgrade(&published.host),
        Arc::clone(dispatcher),
        Arc::new(NativeWebChatWake),
    );
    rig.pane.leases.set_focus_observer(Arc::new({
        let releases = Arc::clone(&releases);
        move |terminal| {
            releases.fetch_add(1, Ordering::SeqCst);
            production(terminal)
        }
    }));
    rig.pane.focus(terminal, false).await;
    assert!(rig.pane.leases.focus_held(terminal).await);
    assert_eq!(releases.load(Ordering::SeqCst), 0);
    assert!(
        rig.pane.writes().is_empty(),
        "the web viewer keeps the hold"
    );

    rig.pane.leases.set_focus(second, web, false).await?;
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    written(&rig, 2).await?;
    assert_eq!(rig.pane.writes(), wake_typed());
    stamped(&rig, session).await
}

/// C9 (D3): the host reads the ledger snapshot as loaded and never saves it. A snapshot still
/// awaiting its subscription leaves the composer unconfirmed, so the wake writes nothing and
/// the file keeps its bytes and its modification time.
#[tokio::test]
async fn a_serve_built_host_never_saves_the_ledger_snapshot() -> Result<()> {
    let home = tempfile::tempdir()?;
    std::fs::create_dir_all(home.path().join("runtime"))?;
    let snapshot = home.path().join("runtime/composer_ledger.json");
    let mut saved = ComposerLedger::default();
    saved.record_spawn(&id(421).to_string(), EPOCH);
    saved.save(&snapshot)?;
    let (bytes, modified) = (
        std::fs::read(&snapshot)?,
        std::fs::metadata(&snapshot)?.modified()?,
    );
    let rig = Rig::published(load_ledger(home.path())).await?;
    rig.publish()?;
    let (session, _terminal) = rig.seat(420).await?;

    assert_eq!(
        rig.dispatch(session).await?,
        skipped("composer_unconfirmed")
    );
    assert!(rig.pane.writes().is_empty());
    assert_eq!(std::fs::read(&snapshot)?, bytes);
    assert_eq!(std::fs::metadata(&snapshot)?.modified()?, modified);
    Ok(())
}
