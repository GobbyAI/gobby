//! Connection-scoped terminal lease state and ordered lifecycle publication.
pub use crate::repository::Backend;
use futures_util::future::BoxFuture;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex as StdMutex, PoisonError, Weak};
use tokio::sync::{Mutex, MutexGuard, OwnedMutexGuard, broadcast, mpsc, watch};
use uuid::Uuid;

mod focus;
pub use focus::{FocusChange, FocusSnapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Viewer {
    Web,
    Gclient,
}
/// The client connection and bound caller that issue a registry operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Requester {
    pub connection: Uuid,
    pub caller: Uuid,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attachment {
    pub terminal_id: Uuid,
    pub id: Uuid,
    pub generation: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentView {
    pub viewport: Option<(u16, u16)>,
    pub scroll_offset: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TerminalView {
    pub holder: Option<Uuid>,
    pub generation: u64,
    pub sizing_owner: Option<Uuid>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sizing {
    pub applied: bool,
    pub owner: Option<Viewer>,
    pub rows: Option<u16>,
    pub cols: Option<u16>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Control {
    pub granted: bool,
    pub reason: Option<String>,
    pub generation: u64,
    pub displaced: Option<Uuid>,
    pub sizing: Option<Sizing>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finalized {
    pub generation: u64,
    pub holder_lost: bool,
    pub sizing: Option<Sizing>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrollApplied {
    pub applied_rows: u64,
    pub max_rows: u64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteAdmit {
    New,
    JoinInflight,
    Replay {
        outcome: String,
        reason: Option<String>,
    },
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleEvent {
    pub daemon_epoch: Uuid,
    pub lifecycle_seq: u64,
    pub terminal_id: Uuid,
    pub attachment_id: Uuid,
    pub kind: String,
    pub generation: u64,
    pub holder: Option<Uuid>,
    pub reason: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicationFault {
    pub connections: BTreeSet<Uuid>,
}
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("stale attachment")]
    StaleAttachment,
    #[error("stale lease generation")]
    StaleGeneration,
    #[error("held")]
    Held,
    #[error("write sequence conflict")]
    WriteConflict,
    #[error("write sequence expired")]
    WriteExpired,
    #[error("write sequence capacity")]
    WriteCapacity,
    #[error("invalid dimensions")]
    InvalidDimensions,
    #[error("safe integer overflow")]
    SafeIntegerOverflow,
    #[error("lifecycle publication fault")]
    PublicationFault,
    #[error("attachment admission is closed for shutdown")]
    AdmissionClosed,
}

/// Connection leases and a bounded, ordered publication stream.
///
/// One mutex serializes terminal transitions with the shared event sequence.
/// After acquiring it, operations do no I/O or awaits: reservation, state change,
/// and publication cannot be interrupted by cancellation. WS owners subscribe to
/// `subscribe_fault` and close the connections named by the sticky fault signal.
///
/// A per-terminal lock, taken before the state mutex, orders control
/// transitions against writes: a takeover waits for an in-flight write, and a
/// write that acquires the lock after a takeover sees the new generation.
pub struct Registry {
    epoch: Uuid,
    events: mpsc::Sender<LifecycleEvent>,
    fault: watch::Sender<Option<PublicationFault>>,
    state: Mutex<RegistryState>,
    terminals: StdMutex<HashMap<Uuid, Weak<Mutex<()>>>>,
    focus_observer: StdMutex<Option<FocusObserver>>,
    focus_changes: broadcast::Sender<FocusChange>,
}

/// Told the terminal whose last focused attachment stopped reporting focus. It is awaited
/// with no registry or terminal lock held, so it may call back into the registry.
pub type FocusObserver = Arc<dyn Fn(Uuid) -> BoxFuture<'static, ()> + Send + Sync>;

const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
const WRITE_CAPACITY: usize = 64;
const MAX_CELLS: i64 = (2 * 1024 * 1024 - 64) / 96;

#[derive(Default)]
struct RegistryState {
    terminals: BTreeMap<Uuid, Terminal>,
    sequence: u64,
    focus_sequence: u64,
    attachment_generation: u64,
    faulted: bool,
    admission_closed: bool,
}
#[derive(Default)]
struct Terminal {
    view: TerminalView,
    records: BTreeMap<Uuid, Record>,
    resize_sequence: u64,
}
struct Record {
    token: Attachment,
    connection: Uuid,
    caller: Uuid,
    viewer: Viewer,
    backend: Backend,
    finalized: bool,
    geometry: Option<(u16, u16)>,
    resize_sequence: u64,
    view: AttachmentView,
    focused: bool,
    message_seq: u64,
    writes: BTreeMap<u64, Write>,
    high_water: Option<u64>,
}

struct Write {
    fingerprint: [u8; 32],
    completion: Option<WriteCompletion>,
    joined: Option<watch::Sender<Option<WriteCompletion>>>,
}

type WriteCompletion = (String, Option<String>);

fn increment(value: u64) -> Result<u64, Error> {
    if value >= MAX_SAFE_INTEGER {
        Err(Error::SafeIntegerOverflow)
    } else {
        Ok(value + 1)
    }
}
pub(crate) fn dimensions(rows: i64, cols: i64) -> Result<(u16, u16), Error> {
    if !(1..=1024).contains(&rows) || !(1..=1024).contains(&cols) || rows * cols > MAX_CELLS {
        return Err(Error::InvalidDimensions);
    }
    Ok((rows as u16, cols as u16))
}
impl Terminal {
    fn check_write_holder(
        &self,
        attachment: Attachment,
        viewer: Viewer,
        generation: u64,
    ) -> Result<(), Error> {
        // A gclient pane holds no lease. Only web writes check control state.
        if viewer == Viewer::Web {
            if self.view.holder != Some(attachment.id) {
                return Err(Error::Held);
            }
            if self.view.generation != generation {
                return Err(Error::StaleGeneration);
            }
        }
        Ok(())
    }

    fn record(&self, token: Attachment, allow_finalized: bool) -> Result<&Record, Error> {
        self.records
            .get(&token.id)
            .filter(|r| r.token == token && (allow_finalized || !r.finalized))
            .ok_or(Error::StaleAttachment)
    }
    fn record_mut(&mut self, token: Attachment) -> Result<&mut Record, Error> {
        self.records
            .get_mut(&token.id)
            .filter(|r| r.token == token && !r.finalized)
            .ok_or(Error::StaleAttachment)
    }
    fn record_owned(
        &self,
        token: Attachment,
        requester: Requester,
        allow_finalized: bool,
    ) -> Result<&Record, Error> {
        let r = self.record(token, allow_finalized)?;
        if r.connection != requester.connection || r.caller != requester.caller {
            return Err(Error::StaleAttachment);
        }
        Ok(r)
    }
    fn record_owned_mut(
        &mut self,
        token: Attachment,
        requester: Requester,
    ) -> Result<&mut Record, Error> {
        self.record_owned(token, requester, false)?;
        self.record_mut(token)
    }
    fn elect(&mut self) -> Option<Sizing> {
        let old = self.view.sizing_owner;
        let sized: Vec<_> = self
            .records
            .values()
            .filter(|r| !r.finalized && r.geometry.is_some())
            .collect();
        let unattended = self.view.holder.is_none()
            && sized
                .iter()
                .all(|r| r.viewer == Viewer::Web && r.backend == Backend::Native);
        self.view.sizing_owner = sized
            .into_iter()
            .filter(|r| {
                unattended || r.viewer != Viewer::Web || self.view.holder == Some(r.token.id)
            })
            .max_by_key(|r| {
                (
                    if r.viewer == Viewer::Web { 2 } else { 1 },
                    r.resize_sequence,
                )
            })
            .map(|r| r.token.id);
        (old != self.view.sizing_owner).then(|| self.sizing(self.view.sizing_owner))
    }
    fn sizing(&self, requested: Option<Uuid>) -> Sizing {
        let owner = self.view.sizing_owner.and_then(|id| self.records.get(&id));
        let applied = requested.is_some() && requested == self.view.sizing_owner;
        let geometry = owner.filter(|_| applied).and_then(|r| r.geometry);
        Sizing {
            applied,
            owner: owner.map(|r| r.viewer),
            rows: geometry.map(|g| g.0),
            cols: geometry.map(|g| g.1),
        }
    }
}
impl RegistryState {
    fn healthy(&mut self, registry: &Registry, connection: Option<Uuid>) -> Result<(), Error> {
        if registry.events.is_closed() {
            registry.fault_locked(self, connection);
        }
        if self.faulted {
            Err(Error::PublicationFault)
        } else {
            Ok(())
        }
    }
    fn focus_held(&self, terminal: Uuid) -> bool {
        self.terminals
            .get(&terminal)
            .is_some_and(|t| t.records.values().any(|r| !r.finalized && r.focused))
    }
    fn terminal(&self, token: Attachment) -> Result<&Terminal, Error> {
        self.terminals
            .get(&token.terminal_id)
            .ok_or(Error::StaleAttachment)
    }
    fn terminal_mut(&mut self, token: Attachment) -> Result<&mut Terminal, Error> {
        self.terminals
            .get_mut(&token.terminal_id)
            .ok_or(Error::StaleAttachment)
    }
}
impl Registry {
    /// Create a daemon epoch with a bounded publication queue.
    ///
    /// # Panics
    /// Panics when `capacity` is zero, which cannot hold a lifecycle transition.
    pub fn new(capacity: usize) -> (Self, mpsc::Receiver<LifecycleEvent>) {
        let (events, rx) = mpsc::channel(capacity);
        let (fault, _) = watch::channel(None);
        let (focus_changes, _) = broadcast::channel(capacity);
        (
            Self {
                epoch: Uuid::new_v4(),
                events,
                fault,
                state: Mutex::new(RegistryState::default()),
                terminals: StdMutex::default(),
                focus_observer: StdMutex::default(),
                focus_changes,
            },
            rx,
        )
    }

    /// Installs the observer of focus loss, replacing any earlier one (Python's
    /// `set_focus_observer`, terminals/leases.py:454-460).
    pub fn set_focus_observer(&self, observer: FocusObserver) {
        *self
            .focus_observer
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(observer);
    }

    /// The terminal's write and control-transition lock. Take it before any
    /// other registry call that locks the state mutex.
    pub async fn lock(&self, terminal: Uuid) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self
                .terminals
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            locks.retain(|_, lock| lock.strong_count() > 0);
            match locks.get(&terminal).and_then(Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(Mutex::new(()));
                    locks.insert(terminal, Arc::downgrade(&lock));
                    lock
                }
            }
        };
        lock.lock_owned().await
    }
    /// Whether `held` is the current lock of `terminal` in this registry.
    pub(crate) fn covers(&self, terminal: Uuid, held: &OwnedMutexGuard<()>) -> bool {
        self.terminals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&terminal)
            .and_then(Weak::upgrade)
            .is_some_and(|lock| Arc::ptr_eq(&lock, OwnedMutexGuard::mutex(held)))
    }
    pub fn epoch(&self) -> Uuid {
        self.epoch
    }
    pub fn subscribe_fault(&self) -> watch::Receiver<Option<PublicationFault>> {
        self.fault.subscribe()
    }
    fn fault_locked(&self, state: &mut RegistryState, connection: Option<Uuid>) {
        if state.faulted {
            return;
        }
        state.faulted = true;
        let mut connections: BTreeSet<_> = state
            .terminals
            .values()
            .flat_map(|t| t.records.values())
            .filter(|r| !r.finalized)
            .map(|r| r.connection)
            .collect();
        connections.extend(connection);
        self.fault
            .send_replace(Some(PublicationFault { connections }));
    }
    fn reserve<'a>(
        &'a self,
        state: &mut RegistryState,
        connection: Option<Uuid>,
    ) -> Result<mpsc::Permit<'a, LifecycleEvent>, Error> {
        state.healthy(self, connection)?;
        match self.events.try_reserve() {
            Ok(permit) => Ok(permit),
            Err(_) => {
                self.fault_locked(state, connection);
                Err(Error::PublicationFault)
            }
        }
    }
    fn event(
        &self,
        token: Attachment,
        sequence: u64,
        kind: &str,
        view: &TerminalView,
        reason: Option<&str>,
    ) -> LifecycleEvent {
        LifecycleEvent {
            daemon_epoch: self.epoch,
            lifecycle_seq: sequence,
            terminal_id: token.terminal_id,
            attachment_id: token.id,
            kind: kind.into(),
            generation: view.generation,
            holder: view.holder,
            reason: reason.map(str::to_owned),
        }
    }
    pub async fn attach(
        &self,
        terminal: Uuid,
        requester: Requester,
        viewer: Viewer,
        backend: Backend,
    ) -> Result<Attachment, Error> {
        let connection = requester.connection;
        let mut state = self.state.lock().await;
        state.healthy(self, Some(connection))?;
        if state.admission_closed {
            return Err(Error::AdmissionClosed);
        }
        let generation = increment(state.attachment_generation)?;
        let sequence = increment(state.sequence)?;
        let permit = self.reserve(&mut state, Some(connection))?;
        let token = Attachment {
            terminal_id: terminal,
            id: Uuid::new_v4(),
            generation,
        };
        let t = state.terminals.entry(terminal).or_default();
        t.records.insert(
            token.id,
            Record {
                token,
                connection,
                caller: requester.caller,
                viewer,
                backend,
                finalized: false,
                geometry: None,
                resize_sequence: 0,
                view: AttachmentView {
                    viewport: None,
                    scroll_offset: 0,
                },
                focused: false,
                message_seq: 0,
                writes: BTreeMap::new(),
                high_water: None,
            },
        );
        let event = self.event(token, sequence, "attached", &t.view, None);
        state.attachment_generation = generation;
        state.sequence = sequence;
        permit.send(event);
        Ok(token)
    }
    pub async fn finalize(
        &self,
        attachment: Attachment,
        requester: Requester,
        reason: &str,
    ) -> Result<Option<Finalized>, Error> {
        let guard = self.lock(attachment.terminal_id).await;
        let mut state = self.state.lock().await;
        state
            .terminal(attachment)?
            .record_owned(attachment, requester, true)?;
        let held = state.focus_held(attachment.terminal_id);
        let finalized = self.finalize_locked(&mut state, attachment, reason).await;
        self.settle_focus(attachment.terminal_id, held, state, guard)
            .await;
        finalized
    }
    /// Fence new attachments and list the live ones shutdown must settle.
    pub async fn close_admission(&self) -> Vec<Attachment> {
        let mut state = self.state.lock().await;
        state.admission_closed = true;
        state
            .terminals
            .values()
            .flat_map(|t| t.records.values())
            .filter(|r| !r.finalized)
            .map(|r| r.token)
            .collect()
    }
    /// Settle one attachment after `close_admission`: finalize it as
    /// `daemon_shutdown`. Dropping the future before the focus observer runs commits
    /// nothing, so the attachment stays live for the shutdown barrier to retry.
    pub async fn finalize_shutdown(
        &self,
        attachment: Attachment,
    ) -> Result<Option<Finalized>, Error> {
        let guard = self.lock(attachment.terminal_id).await;
        let mut state = self.state.lock().await;
        let held = state.focus_held(attachment.terminal_id);
        let finalized = self
            .finalize_locked(&mut state, attachment, "daemon_shutdown")
            .await;
        self.settle_focus(attachment.terminal_id, held, state, guard)
            .await;
        finalized
    }
    async fn finalize_locked(
        &self,
        state: &mut RegistryState,
        attachment: Attachment,
        reason: &str,
    ) -> Result<Option<Finalized>, Error> {
        state.healthy(self, None)?;
        let t = state.terminal(attachment)?;
        let r = t.record(attachment, true)?;
        if r.finalized {
            return Ok(None);
        }
        let holder_lost = t.view.holder == Some(attachment.id);
        let generation = if holder_lost {
            increment(t.view.generation)?
        } else {
            t.view.generation
        };
        let sequence = increment(state.sequence)?;
        let permit = self.reserve(state, None)?;
        let t = state.terminal_mut(attachment)?;
        if holder_lost {
            t.view.holder = None;
        }
        t.view.generation = generation;
        let r = t.record_mut(attachment)?;
        r.finalized = true;
        r.focused = false;
        r.writes.clear();
        let sizing = t.elect();
        let sizing = if t.records.values().all(|r| r.finalized) {
            Some(t.sizing(None))
        } else {
            sizing
        };
        let event = self.event(attachment, sequence, "finalized", &t.view, Some(reason));
        state.sequence = sequence;
        permit.send(event);
        Ok(Some(Finalized {
            generation,
            holder_lost,
            sizing,
        }))
    }
    /// Take the writer lease. A takeover publishes `lease_lost` for the displaced
    /// holder in the same step that changes the holder.
    pub async fn take_control(
        &self,
        attachment: Attachment,
        requester: Requester,
        takeover: bool,
    ) -> Result<Control, Error> {
        let guard = self.lock(attachment.terminal_id).await;
        let mut state = self.state.lock().await;
        state.healthy(self, None)?;
        let held = state.focus_held(attachment.terminal_id);
        let t = state.terminal(attachment)?;
        let viewer = t.record_owned(attachment, requester, false)?.viewer;
        let answer = |granted, reason: Option<&str>| Control {
            granted,
            reason: reason.map(str::to_owned),
            generation: t.view.generation,
            displaced: None,
            sizing: None,
        };
        if viewer != Viewer::Web {
            return Ok(answer(false, Some("not_web_viewer")));
        }
        if t.view.holder == Some(attachment.id) {
            return Ok(answer(true, None));
        }
        if t.view.holder.is_some() && !takeover {
            return Ok(answer(false, Some("held")));
        }
        let displaced = t
            .view
            .holder
            .and_then(|id| t.records.get(&id))
            .map(|r| r.token);
        let generation = increment(t.view.generation)?;
        let lost = match displaced {
            Some(token) => {
                let sequence = increment(state.sequence)?;
                Some((token, sequence, self.reserve(&mut state, None)?))
            }
            None => None,
        };
        let t = state.terminal_mut(attachment)?;
        if let Some(token) = displaced {
            t.record_mut(token)?.focused = false;
        }
        t.view.generation = generation;
        t.view.holder = Some(attachment.id);
        let sizing = t.elect();
        if let Some((token, sequence, permit)) = lost {
            let event = self.event(token, sequence, "lease_lost", &t.view, None);
            state.sequence = sequence;
            permit.send(event);
        }
        self.settle_focus(attachment.terminal_id, held, state, guard)
            .await;
        Ok(Control {
            granted: true,
            reason: None,
            generation,
            displaced: displaced.map(|token| token.id),
            sizing,
        })
    }

    /// Release the writer lease. A live attachment that does not hold it gets the
    /// same `released` answer with nothing changed.
    pub async fn release_control(
        &self,
        attachment: Attachment,
        requester: Requester,
    ) -> Result<Control, Error> {
        let guard = self.lock(attachment.terminal_id).await;
        let mut state = self.state.lock().await;
        state.healthy(self, None)?;
        let held = state.focus_held(attachment.terminal_id);
        let t = state.terminal_mut(attachment)?;
        t.record_owned(attachment, requester, false)?;
        let mut sizing = None;
        if t.view.holder == Some(attachment.id) {
            t.view.generation = increment(t.view.generation)?;
            t.view.holder = None;
            t.record_mut(attachment)?.focused = false;
            sizing = t.elect();
        }
        let generation = t.view.generation;
        self.settle_focus(attachment.terminal_id, held, state, guard)
            .await;
        Ok(Control {
            granted: false,
            reason: Some("released".into()),
            generation,
            displaced: None,
            sizing,
        })
    }

    /// Record whether the viewer of `attachment` reports focus.
    pub async fn set_focus(
        &self,
        attachment: Attachment,
        requester: Requester,
        focused: bool,
    ) -> Result<(), Error> {
        let guard = self.lock(attachment.terminal_id).await;
        let mut state = self.state.lock().await;
        state.healthy(self, None)?;
        let held = state.focus_held(attachment.terminal_id);
        state
            .terminal_mut(attachment)?
            .record_owned_mut(attachment, requester)?
            .focused = focused;
        self.settle_focus(attachment.terminal_id, held, state, guard)
            .await;
        Ok(())
    }

    /// Whether any live attachment of `terminal` reports focus.
    pub async fn focus_held(&self, terminal: Uuid) -> bool {
        self.state.lock().await.focus_held(terminal)
    }

    /// Ends a control transition: releases both locks, then tells the observer when the
    /// transition took the terminal's last focus, `held` being the focus before it.
    async fn settle_focus(
        &self,
        terminal: Uuid,
        held: bool,
        mut state: MutexGuard<'_, RegistryState>,
        guard: OwnedMutexGuard<()>,
    ) {
        let focused = state.focus_held(terminal);
        if held != focused {
            state.focus_sequence += 1;
            let _ = self.focus_changes.send(FocusChange {
                sequence: state.focus_sequence,
                terminal_id: terminal,
                focused,
            });
        }
        drop(state);
        drop(guard);
        if !held || focused {
            return;
        }
        let observer = self
            .focus_observer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(observer) = observer {
            observer(terminal).await;
        }
    }

    /// The next relayed message number of `attachment`, starting at 1.
    pub async fn next_message_seq(&self, attachment: Attachment) -> Result<u64, Error> {
        let mut state = self.state.lock().await;
        state.healthy(self, None)?;
        let r = state.terminal_mut(attachment)?.record_mut(attachment)?;
        r.message_seq = increment(r.message_seq)?;
        Ok(r.message_seq)
    }

    /// Whether `attachment` is a live gclient record: it holds no lease, so its
    /// operator writes are admitted without a holder or generation check. A
    /// finalized record admits nothing, as in the Python registry.
    pub async fn is_gclient_attachment(&self, terminal: Uuid, attachment: Uuid) -> bool {
        let state = self.state.lock().await;
        state
            .terminals
            .get(&terminal)
            .and_then(|t| t.records.get(&attachment))
            .is_some_and(|r| !r.finalized && r.viewer == Viewer::Gclient)
    }

    pub(crate) async fn holder_info(
        &self,
        row: &crate::repository::Terminal,
    ) -> Option<serde_json::Value> {
        let state = self.state.lock().await;
        let terminal = state.terminals.get(&row.id)?;
        let id = terminal.view.holder?;
        let record = terminal.records.get(&id)?;
        let kind = match record.viewer {
            Viewer::Web => "web",
            Viewer::Gclient => "gclient",
        };
        Some(serde_json::json!({
            "attachment_id": id.simple().to_string(),
            "kind": kind,
            "session_ref": row.session_id,
        }))
    }

    pub(crate) async fn current_sizing(&self, terminal: Uuid) -> Option<Sizing> {
        let state = self.state.lock().await;
        let terminal = state.terminals.get(&terminal)?;
        Some(terminal.sizing(terminal.view.sizing_owner))
    }

    pub async fn snapshot(&self, terminal: Uuid) -> TerminalView {
        self.state
            .lock()
            .await
            .terminals
            .get(&terminal)
            .map(|t| t.view.clone())
            .unwrap_or_default()
    }
    pub async fn attachment(&self, attachment: Attachment) -> Result<AttachmentView, Error> {
        let mut state = self.state.lock().await;
        state.healthy(self, None)?;
        Ok(state
            .terminal(attachment)?
            .record(attachment, false)?
            .view
            .clone())
    }
    pub async fn resize(
        &self,
        attachment: Attachment,
        requester: Requester,
        rows: i64,
        cols: i64,
    ) -> Result<Sizing, Error> {
        let mut state = self.state.lock().await;
        state.healthy(self, None)?;
        let t = state.terminal_mut(attachment)?;
        t.record_owned(attachment, requester, false)?;
        let geometry = dimensions(rows, cols)?;
        let sequence = increment(t.resize_sequence)?;
        let r = t.record_mut(attachment)?;
        r.geometry = Some(geometry);
        r.resize_sequence = sequence;
        t.resize_sequence = sequence;
        t.elect();
        Ok(t.sizing(Some(attachment.id)))
    }
    pub async fn set_viewport(
        &self,
        attachment: Attachment,
        requester: Requester,
        rows: i64,
        cols: i64,
    ) -> Result<(u16, u16), Error> {
        let mut state = self.state.lock().await;
        state.healthy(self, None)?;
        let r = state
            .terminal_mut(attachment)?
            .record_owned_mut(attachment, requester)?;
        let geometry = dimensions(rows, cols)?;
        r.view.viewport = Some(geometry);
        Ok(geometry)
    }
    pub async fn set_scroll(
        &self,
        attachment: Attachment,
        requester: Requester,
        rows: i64,
        max: i64,
    ) -> Result<ScrollApplied, Error> {
        let mut state = self.state.lock().await;
        state.healthy(self, None)?;
        let r = state
            .terminal_mut(attachment)?
            .record_owned_mut(attachment, requester)?;
        if rows.unsigned_abs() > MAX_SAFE_INTEGER || max.unsigned_abs() > MAX_SAFE_INTEGER {
            return Err(Error::SafeIntegerOverflow);
        }
        let max_rows = max.max(0) as u64;
        let applied_rows = (rows.max(0) as u64).min(max_rows);
        r.view.scroll_offset = applied_rows;
        Ok(ScrollApplied {
            applied_rows,
            max_rows,
        })
    }
    pub async fn admit_write(
        &self,
        attachment: Attachment,
        requester: Requester,
        expected_generation: u64,
        seq: u64,
        kind: &str,
        payload: &[u8],
    ) -> Result<WriteAdmit, Error> {
        let mut state = self.state.lock().await;
        state.healthy(self, None)?;
        let t = state.terminal_mut(attachment)?;
        let viewer = t.record_owned(attachment, requester, false)?.viewer;
        if seq > MAX_SAFE_INTEGER || expected_generation > MAX_SAFE_INTEGER {
            return Err(Error::SafeIntegerOverflow);
        }
        t.check_write_holder(attachment, viewer, expected_generation)?;
        let r = t.record_mut(attachment)?;
        let mut hash = Sha256::new();
        hash.update((kind.len() as u64).to_be_bytes());
        hash.update(kind.as_bytes());
        hash.update(payload);
        let fingerprint: [u8; 32] = hash.finalize().into();
        if let Some(write) = r.writes.get(&seq) {
            if write.fingerprint != fingerprint {
                return Err(Error::WriteConflict);
            }
            return Ok(match &write.completion {
                None => WriteAdmit::JoinInflight,
                Some((outcome, reason)) => WriteAdmit::Replay {
                    outcome: outcome.clone(),
                    reason: reason.clone(),
                },
            });
        }
        if r.high_water.is_some_and(|high| seq <= high) {
            return Err(Error::WriteExpired);
        }
        if r.writes.len() >= WRITE_CAPACITY {
            if r.writes
                .first_key_value()
                .is_some_and(|(_, w)| w.completion.is_none())
            {
                return Err(Error::WriteCapacity);
            }
            r.writes.pop_first();
        }
        r.high_water = Some(seq);
        r.writes.insert(
            seq,
            Write {
                fingerprint,
                completion: None,
                joined: None,
            },
        );
        Ok(WriteAdmit::New)
    }

    pub(crate) async fn check_write_lease(
        &self,
        attachment: Attachment,
        requester: Requester,
        generation: u64,
    ) -> Result<(), Error> {
        let mut state = self.state.lock().await;
        state.healthy(self, None)?;
        let terminal = state.terminal(attachment)?;
        let viewer = terminal.record_owned(attachment, requester, false)?.viewer;
        terminal.check_write_holder(attachment, viewer, generation)
    }

    pub(crate) async fn join_write(
        &self,
        attachment: Attachment,
        requester: Requester,
        seq: u64,
    ) -> Option<WriteCompletion> {
        let mut joined = {
            let mut state = self.state.lock().await;
            let record = state
                .terminal_mut(attachment)
                .ok()?
                .record_owned_mut(attachment, requester)
                .ok()?;
            let write = record.writes.get_mut(&seq)?;
            if let Some(completion) = &write.completion {
                return Some(completion.clone());
            }
            write
                .joined
                .get_or_insert_with(|| watch::Sender::new(None))
                .subscribe()
        };
        let completion = joined.wait_for(Option::is_some).await.ok()?;
        completion.clone()
    }
    pub async fn complete_write(
        &self,
        attachment: Attachment,
        requester: Requester,
        seq: u64,
        outcome: &str,
        reason: Option<&str>,
    ) -> Result<(), Error> {
        let mut state = self.state.lock().await;
        state.healthy(self, None)?;
        let r = state
            .terminal_mut(attachment)?
            .record_owned_mut(attachment, requester)?;
        if seq > MAX_SAFE_INTEGER {
            return Err(Error::SafeIntegerOverflow);
        }
        if let Some(write) = r.writes.get_mut(&seq)
            && write.completion.is_none()
        {
            let completion = (outcome.into(), reason.map(str::to_owned));
            if let Some(joined) = write.joined.take() {
                joined.send_replace(Some(completion.clone()));
            }
            write.completion = Some(completion);
        }
        Ok(())
    }
}
