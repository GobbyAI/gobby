//! Bounded broadcast fanout to authenticated logical connections.
//!
//! Each registered connection owns its subscription state and a FIFO of
//! batches drained by its own writer task. Subscription updates and
//! publication selection share one short state lock that is released before
//! any socket I/O, so a client's acknowledgement is queued ahead of every
//! publication its new state selects. Publishing only enqueues: each selected
//! connection either queues the batch or is retired, and a stalled socket
//! never delays another. Retirement happens once and runs the caller's
//! cleanup once; nothing is replayed to a later connection.

use std::collections::hash_map::{self, HashMap};
use std::collections::{BTreeMap, VecDeque};
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Sink, SinkExt};
use gobby_core::family::websocket::{WsConnectionId, WsFrame, WsSendRefused, WsSender};
use gobby_core::family::{ConfigEpoch, FramePublisher, PublishRefused};
use gobby_core::route_family::BoxFut;
use gobby_terminals::{WorkspaceEventScope, WorkspaceSubscription};
use serde_json::Value;
use serde_json::value::RawValue;
use tokio::sync::{Notify, oneshot};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};

use super::dispatch::BROWSER_REFUSED;
pub use super::queue_budget::MAX_QUEUED_BYTES;
use super::queue_budget::{Overflow, QueueBudget, append_bytes, overflow_frame};
use super::subscriptions::{
    EntryMode, Inbound, SubscriptionState, is_subscription_control, parse_control,
};

/// Whether a confined caller's frame meets Python's uniform refusal. Python answers invalid
/// JSON and a non-object first, then holds the caller to its allow-list, which names no
/// control and no frame without a string type.
fn confined_refusal(text: &str) -> bool {
    match parse_control(text) {
        Ok(control) => control.is_some(),
        // The same object read as `parse_control`, so an escaped key is still an object.
        Err(_) => serde_json::from_str::<BTreeMap<String, &RawValue>>(text).is_ok(),
    }
}

pub(super) enum BridgeInput<'a> {
    Text(&'a str),
    Binary(Option<&'a str>),
}

fn subscription_reply(state: &mut SubscriptionState, text: &str) -> Option<Utf8Bytes> {
    match state.apply_subscription_request(text) {
        Inbound::Application(_) => None,
        Inbound::Ack(ack) => Some(Utf8Bytes::from(ack)),
        Inbound::Rejected(error) => Some(Utf8Bytes::from_static(error)),
    }
}

/// Longest one frame send may stall before its client is retired.
const SEND_TIMEOUT: Duration = Duration::from_secs(2);
/// Longest the 1011 close of a retired client may take.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// One authenticated logical connection, named by the admitting caller. The
/// broker never discovers principals or admits clients itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnectionId(u64);

impl ConnectionId {
    pub fn new(id: u64) -> Self {
        Self(id)
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

/// One frame in a batch, in the form the writer sends it.
#[derive(Debug, Clone)]
enum Frame {
    Text(Utf8Bytes),
    Binary(Bytes),
    Ping,
    Close(CloseFrame),
}

impl Frame {
    fn message(&self) -> Message {
        match self {
            Self::Text(text) => Message::Text(text.clone()),
            Self::Binary(bytes) => Message::Binary(bytes.clone()),
            Self::Ping => Message::Ping(Bytes::new()),
            Self::Close(frame) => Message::Close(Some(frame.clone())),
        }
    }
}

/// Immutable frames delivered together, in order. Clones share the frame
/// bytes, so every recipient of a publication holds the same copy.
#[derive(Debug, Clone)]
pub struct Batch {
    frames: Arc<[Frame]>,
    bytes: usize,
}

/// The batch is larger than a whole connection queue, so it could never fit.
#[derive(Debug, PartialEq, Eq)]
pub struct BatchTooLarge;

impl Batch {
    pub fn new(frames: Vec<String>) -> Result<Self, BatchTooLarge> {
        let bytes = frames.iter().map(String::len).sum();
        if bytes > MAX_QUEUED_BYTES {
            return Err(BatchTooLarge);
        }
        let frames = frames
            .into_iter()
            .map(|text| Frame::Text(Utf8Bytes::from(text)))
            .collect();
        Ok(Self { frames, bytes })
    }

    /// One text frame, bounded like a whole queue.
    pub fn text(frame: Utf8Bytes) -> Result<Self, BatchTooLarge> {
        let bytes = frame.len();
        if bytes > MAX_QUEUED_BYTES {
            return Err(BatchTooLarge);
        }
        Ok(Self::with(Frame::Text(frame), bytes))
    }

    /// One binary frame, bounded like a whole queue.
    pub fn binary(frame: Bytes) -> Result<Self, BatchTooLarge> {
        let bytes = frame.len();
        if bytes > MAX_QUEUED_BYTES {
            return Err(BatchTooLarge);
        }
        Ok(Self::with(Frame::Binary(frame), bytes))
    }

    fn single(frame: Utf8Bytes) -> Self {
        let bytes = frame.len();
        Self::with(Frame::Text(frame), bytes)
    }

    /// A keepalive ping with an empty payload.
    fn ping() -> Self {
        Self::with(Frame::Ping, 0)
    }

    /// An ordered close.
    fn close(frame: CloseFrame) -> Self {
        let bytes = frame.reason.len();
        Self::with(Frame::Close(frame), bytes)
    }

    fn with(frame: Frame, bytes: usize) -> Self {
        Self {
            frames: Arc::from([frame]),
            bytes,
        }
    }
}

/// The connection handle is already registered and live.
#[derive(Debug, PartialEq, Eq)]
pub struct AlreadyRegistered;

/// One registration of a connection handle. The caller drives that
/// connection through it, and it never reaches a later registration that
/// reuses the handle.
#[derive(Clone)]
pub struct Registration {
    id: ConnectionId,
    link: Arc<Link>,
}

impl Registration {
    pub fn id(&self) -> ConnectionId {
        self.id
    }
}

impl std::fmt::Debug for Registration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registration")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
enum Retirement {
    Overflow(Overflow),
    SendTimeout,
    Disconnected,
    /// A close the caller chose, sent to the peer as given.
    Closed(CloseFrame),
}

impl Retirement {
    /// Close frame for a peer that may still read it; a disconnected peer
    /// gets none.
    fn close_frame(&self) -> Option<CloseFrame> {
        let (code, reason) = match self {
            Self::Overflow(_) => return Some(overflow_frame()),
            Self::SendTimeout => (CloseCode::Error, "Broadcast send timed out"),
            Self::Disconnected => return None,
            Self::Closed(frame) => return Some(frame.clone()),
        };
        Some(CloseFrame {
            code,
            reason: Utf8Bytes::from_static(reason),
        })
    }
}

#[derive(Default)]
struct Queue {
    batches: VecDeque<QueuedBatch>,
    bytes: usize,
    retirement: Option<Retirement>,
    retirement_completion: Option<Completion>,
}

type Completion = oneshot::Sender<()>;
type Rejected = (Retirement, Option<Completion>);

struct QueuedBatch {
    batch: Batch,
    completion: Option<Completion>,
    charge: usize,
}

/// Shared by one connection's registry entry and its writer task.
#[derive(Default)]
struct Link {
    limit: usize,
    queue: Mutex<Queue>,
    ready: Notify,
    retired: Notify,
}

impl Link {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push(&self, batch: Batch, completion: Option<Completion>) -> Result<(), Rejected> {
        let mut queue = self.lock();
        if let Some(reason) = &queue.retirement {
            return Err((reason.clone(), completion));
        }
        // Include deque spare slots, the shared frame allocation, and a receipt when present.
        let receipt = if completion.is_some() { 128 } else { 0 };
        let overhead = 2 * size_of::<QueuedBatch>() + 2 * size_of::<usize>() + receipt;
        let charge = batch
            .bytes
            .saturating_add(overhead)
            .saturating_add(batch.frames.len().saturating_mul(size_of::<Frame>()));
        queue.bytes = match append_bytes(queue.bytes, charge, self.limit) {
            Ok(bytes) => bytes,
            Err(overflow) => return Err((Retirement::Overflow(overflow), completion)),
        };
        queue.batches.push_back(QueuedBatch {
            batch,
            completion,
            charge,
        });
        drop(queue);
        self.ready.notify_one();
        Ok(())
    }

    fn pop(&self) -> Result<Option<QueuedBatch>, Retirement> {
        let mut queue = self.lock();
        if let Some(retirement) = &queue.retirement {
            return Err(retirement.clone());
        }
        let queued = queue.batches.pop_front();
        if let Some(queued) = &queued {
            queue.bytes -= queued.charge;
        }
        Ok(queued)
    }

    /// Records the first retirement and returns it; later calls only observe.
    fn retire(&self, reason: Retirement, completion: Option<Completion>) -> Retirement {
        let mut queue = self.lock();
        if let Some(first) = &queue.retirement {
            return first.clone();
        }
        queue.retirement = Some(reason.clone());
        queue.retirement_completion = completion;
        queue.batches.clear();
        queue.bytes = 0;
        drop(queue);
        if let Retirement::Overflow(overflow) = &reason {
            overflow.log();
        }
        self.retired.notify_one();
        reason
    }
}

mod direct;
mod hook_events;
pub use hook_events::HookEventPublisher;

struct Entry {
    confined: bool,
    broadcast_ready: bool,
    state: SubscriptionState,
    observation_subscriptions: SubscriptionState,
    workspace_subscriptions: Vec<WorkspaceSubscription>,
    hook_observation: Option<hook_events::HookObservationScope>,
    link: Arc<Link>,
}

impl Entry {
    /// Whether a broadcast routed by `filter` reaches this connection.
    fn takes(&self, filter: &Value) -> bool {
        if self.observation_subscriptions.matches_confined(filter) {
            return true;
        }
        if self.confined {
            self.state.matches_confined(filter)
        } else {
            self.state.matches_broadcast(filter)
        }
    }
}

type Entries = HashMap<ConnectionId, Entry>;

/// Retires a registered connection; an absent one is already retired.
fn retire(entries: &mut Entries, id: ConnectionId, reason: Retirement) {
    if let Some(entry) = entries.remove(&id) {
        entry.link.retire(reason, None);
    }
}

/// The registry entry `registration` still owns. A retired registration owns
/// none, even when a fresh connection has since reused its handle.
fn owned<'a>(entries: &'a mut Entries, registration: &Registration) -> Option<&'a mut Entry> {
    entries
        .get_mut(&registration.id)
        .filter(|entry| Arc::ptr_eq(&entry.link, &registration.link))
}

/// Queues `batch` for one connection, retiring it when the batch does not fit.
fn deliver(
    entries: &mut Entries,
    registration: &Registration,
    batch: Batch,
    completion: Option<Completion>,
    greeting: bool,
) {
    let Some(entry) = owned(entries, registration) else {
        return;
    };
    if let Err((reason, _)) = entry.link.push(batch, completion) {
        retire(entries, registration.id, reason);
    } else if greeting {
        entry.broadcast_ready = true;
    }
}

/// Fanout to every registered connection, shared by both public entries.
#[derive(Clone, Default)]
pub struct BroadcastBroker {
    entries: Arc<Mutex<Entries>>,
    budget: Arc<QueueBudget>,
    #[cfg(unix)]
    pane_refs: Option<crate::workspace_effects::pane_refs::Publisher>,
}

impl BroadcastBroker {
    #[cfg(unix)]
    pub(crate) fn with_pane_refs(
        mut self,
        publisher: crate::workspace_effects::pane_refs::Publisher,
    ) -> Self {
        self.pane_refs = Some(publisher);
        self
    }

    fn workspace_committed(&self) {
        #[cfg(unix)]
        if let Some(publisher) = self.pane_refs.as_ref() {
            publisher.refresh();
        }
    }

    #[cfg(unix)]
    pub(crate) fn pane_refs(&self) -> Option<&crate::workspace_effects::pane_refs::Publisher> {
        self.pane_refs.as_ref()
    }

    /// Latch the startup queue budget before registering public connections.
    pub fn configure_queue(&self, config: &ConfigEpoch) {
        self.budget.configure(config);
    }

    pub(super) fn queue_limit(&self) -> usize {
        self.budget.limit()
    }

    /// A sender bound to the given registration.
    pub fn sender(&self, registration: &Registration) -> Arc<dyn WsSender> {
        Arc::new(RegisteredSender {
            broker: self.clone(),
            registration: registration.clone(),
        })
    }

    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers an authenticated connection in its entry mode's initial
    /// state and starts its writer, which must run inside a Tokio runtime.
    /// `cleanup` runs once, after the connection is retired.
    pub fn register<S>(
        &self,
        id: ConnectionId,
        entry: EntryMode,
        confined: bool,
        sink: S,
        cleanup: impl FnOnce() + Send + 'static,
    ) -> Result<Registration, AlreadyRegistered>
    where
        S: Sink<Message> + Send + 'static,
    {
        self.register_entry(id, entry, confined, sink, cleanup, true)
    }

    /// Browser fanout starts only after the welcome is in the writer queue.
    pub(super) fn register_greeting<S>(
        &self,
        id: ConnectionId,
        entry: EntryMode,
        confined: bool,
        sink: S,
        cleanup: impl FnOnce() + Send + 'static,
    ) -> Result<Registration, AlreadyRegistered>
    where
        S: Sink<Message> + Send + 'static,
    {
        self.register_entry(
            id,
            entry,
            confined,
            sink,
            cleanup,
            entry != EntryMode::Browser,
        )
    }

    fn register_entry<S>(
        &self,
        id: ConnectionId,
        entry: EntryMode,
        confined: bool,
        sink: S,
        cleanup: impl FnOnce() + Send + 'static,
        broadcast_ready: bool,
    ) -> Result<Registration, AlreadyRegistered>
    where
        S: Sink<Message> + Send + 'static,
    {
        let registration = Registration {
            id,
            link: Arc::new(Link {
                limit: self.queue_limit(),
                ..Link::default()
            }),
        };
        match self.entries().entry(id) {
            hash_map::Entry::Occupied(_) => return Err(AlreadyRegistered),
            hash_map::Entry::Vacant(vacant) => {
                vacant.insert(Entry {
                    confined,
                    broadcast_ready,
                    state: SubscriptionState::new(entry),
                    observation_subscriptions: SubscriptionState::Absent,
                    workspace_subscriptions: Vec::new(),
                    hook_observation: None,
                    link: Arc::clone(&registration.link),
                });
            }
        }
        tokio::spawn(write(self.clone(), registration.clone(), sink, cleanup));
        Ok(registration)
    }

    /// Resolves one inbound text frame. A subscription control is answered
    /// on the connection's writer in the same critical section as its state
    /// change, and `None` is returned; an application frame is returned
    /// unchanged. A retired connection's frames are dropped.
    pub fn receive<'a>(&self, registration: &Registration, text: &'a str) -> Option<&'a str> {
        self.receive_with(registration, |entry| {
            if entry.confined && confined_refusal(text) {
                Some(Utf8Bytes::from_static(BROWSER_REFUSED))
            } else {
                subscription_reply(&mut entry.state, text)
            }
        })
        .then_some(text)
    }

    /// Apply broker controls and return whether the bridge may dispatch the frame.
    pub(super) fn receive_bridge(
        &self,
        registration: &Registration,
        input: BridgeInput<'_>,
    ) -> bool {
        self.receive_with(registration, |entry| {
            if entry.confined {
                let text = match input {
                    BridgeInput::Text(text) => Some(text),
                    BridgeInput::Binary(text) => text,
                };
                let allowed = text.is_some_and(|text| matches!(parse_control(text), Ok(None)));
                return (!allowed).then(|| Utf8Bytes::from_static(BROWSER_REFUSED));
            }
            match input {
                BridgeInput::Text(text) => subscription_reply(&mut entry.state, text),
                BridgeInput::Binary(Some(text)) if is_subscription_control(text) => {
                    subscription_reply(&mut entry.state, text)
                }
                BridgeInput::Binary(_) => None,
            }
        })
    }

    fn receive_with(
        &self,
        registration: &Registration,
        reply: impl FnOnce(&mut Entry) -> Option<Utf8Bytes>,
    ) -> bool {
        let mut entries = self.entries();
        let Some(entry) = owned(&mut entries, registration) else {
            return false;
        };
        let Some(reply) = reply(entry) else {
            return true;
        };
        deliver(
            &mut entries,
            registration,
            Batch::single(reply),
            None,
            false,
        );
        false
    }

    /// Queues `batch` for every connection whose subscriptions select
    /// `filter`, the original message even when the frames are fragments.
    /// Returns once each selected connection has queued it or been retired.
    pub fn publish(&self, filter: &Value, batch: &Batch) {
        if filter["type"] == "workspace_event" {
            self.workspace_committed();
        }
        self.publish_selected(batch, |entry| entry.takes(filter));
    }

    /// Closes every connection `publish` would select for `filter`, and returns how many.
    pub(super) fn retire_matching(
        &self,
        filter: &Value,
        code: CloseCode,
        reason: &'static str,
    ) -> usize {
        let mut entries = self.entries();
        let matching: Vec<ConnectionId> = entries
            .iter()
            .filter(|(_, entry)| entry.broadcast_ready && entry.takes(filter))
            .map(|(id, _)| *id)
            .collect();
        for id in &matching {
            let frame = CloseFrame {
                code,
                reason: Utf8Bytes::from_static(reason),
            };
            retire(&mut entries, *id, Retirement::Closed(frame));
        }
        matching.len()
    }

    /// Queues `batch` for every connection whose id `selects` keeps, whatever its
    /// subscriptions. The one caller is the hold-open pending-tool frame, which Python sends
    /// to every client of the session's conversation.
    pub fn publish_where(&self, batch: &Batch, selects: &dyn Fn(WsConnectionId) -> bool) {
        let mut registrations: Vec<_> = self
            .entries()
            .iter()
            .filter(|(_, entry)| entry.broadcast_ready)
            .map(|(&id, entry)| Registration {
                id,
                link: Arc::clone(&entry.link),
            })
            .collect();
        // The selector may take locks used by callers that enqueue through this broker.
        registrations.retain(|registration| selects(WsConnectionId::new(registration.id.get())));
        let mut entries = self.entries();
        for registration in registrations {
            deliver(&mut entries, &registration, batch.clone(), None, false);
        }
    }

    fn publish_selected(&self, batch: &Batch, selects: impl Fn(&Entry) -> bool) {
        self.publish_selected_by(batch, |_, entry| selects(entry));
    }

    fn publish_selected_by(&self, batch: &Batch, selects: impl Fn(ConnectionId, &Entry) -> bool) {
        let mut entries = self.entries();
        let overflowed: Vec<_> = entries
            .iter()
            .filter(|(id, entry)| entry.broadcast_ready && selects(**id, entry))
            .filter_map(|(&id, entry)| {
                entry
                    .link
                    .push(batch.clone(), None)
                    .err()
                    .map(|(reason, _)| (id, reason))
            })
            .collect();
        for (id, reason) in overflowed {
            retire(&mut entries, id, reason);
        }
    }

    /// Registers a workspace selector supplied by the server after verifying access.
    pub fn subscribe_workspace(
        &self,
        registration: &Registration,
        subscription: WorkspaceSubscription,
    ) -> Result<(), PublishRefused> {
        let mut entries = self.entries();
        let entry = owned(&mut entries, registration).ok_or(PublishRefused)?;
        if entry.confined != subscription.project_id.is_some() {
            return Err(PublishRefused);
        }
        if !entry.workspace_subscriptions.contains(&subscription) {
            entry.workspace_subscriptions.push(subscription);
        }
        Ok(())
    }

    /// Publishes a workspace batch whose scope was determined by the event producer.
    /// Only server-registered workspace selectors can select the batch.
    pub fn publish_workspace(
        &self,
        workspace_id: &str,
        scope: WorkspaceEventScope<'_>,
        batch: &Batch,
    ) {
        self.workspace_committed();
        self.publish_selected(batch, |entry| {
            entry
                .workspace_subscriptions
                .iter()
                .any(|subscription| subscription.selects(workspace_id, scope))
        });
    }

    /// Queues a direct reply on the connection's writer, bypassing the
    /// subscription filter.
    pub fn reply(&self, registration: &Registration, batch: Batch) {
        deliver(&mut self.entries(), registration, batch, None, false);
    }

    pub(super) fn greet(
        &self,
        registration: &Registration,
        frame: WsFrame,
    ) -> BoxFut<'_, Result<(), WsSendRefused>> {
        self.send_frame(registration, frame, true)
    }

    fn send_frame(
        &self,
        registration: &Registration,
        frame: WsFrame,
        greeting: bool,
    ) -> BoxFut<'_, Result<(), WsSendRefused>> {
        let batch = match frame {
            WsFrame::Text(text) => Batch::text(text.into()),
            WsFrame::Binary(bytes) => Batch::binary(bytes.into()),
        };
        let Ok(batch) = batch else {
            return Box::pin(async { Err(WsSendRefused) });
        };
        let (completion, receipt) = oneshot::channel();
        deliver(
            &mut self.entries(),
            registration,
            batch,
            Some(completion),
            greeting,
        );
        Box::pin(async move { receipt.await.map_err(|_| WsSendRefused) })
    }

    /// Queues one fixed text reply on the connection's writer.
    pub(super) fn reply_static(&self, registration: &Registration, frame: &'static str) {
        self.reply(registration, Batch::single(Utf8Bytes::from_static(frame)));
    }

    /// Adds server-side subscriptions to one live connection. A retired
    /// connection is ignored.
    pub fn add_subscriptions(&self, id: ConnectionId, events: Vec<String>) {
        let _ = self.subscribe(id, events);
    }

    /// Capture the registration before looking up an observation target.
    pub(crate) fn observation_registration(&self, id: ConnectionId) -> Option<Registration> {
        self.entries().get(&id).map(|entry| Registration {
            id,
            link: Arc::clone(&entry.link),
        })
    }

    /// Replaces only the named observation subscriptions of a live registration.
    pub fn replace_server_subscriptions(
        &self,
        registration: &Registration,
        previous: &[String],
        next: Vec<String>,
    ) -> bool {
        let mut entries = self.entries();
        let Some(entry) = owned(&mut entries, registration) else {
            return false;
        };
        if let SubscriptionState::Initialized(events) = &mut entry.observation_subscriptions {
            events.retain(|event| !previous.contains(event));
        }
        entry
            .observation_subscriptions
            .add_server_subscriptions(next);
        true
    }

    pub(crate) fn clear_observation_subscriptions(&self, id: ConnectionId) {
        if let Some(entry) = self.entries().get_mut(&id)
            && let SubscriptionState::Initialized(events) = &mut entry.observation_subscriptions
        {
            events.clear();
        }
    }

    pub(super) fn add_bound_subscriptions(&self, registration: &Registration, events: Vec<String>) {
        if let Some(entry) = owned(&mut self.entries(), registration) {
            entry.state.add_server_subscriptions(events);
        }
    }

    fn subscribe(&self, id: ConnectionId, events: Vec<String>) -> Result<(), PublishRefused> {
        let mut entries = self.entries();
        let entry = entries.get_mut(&id).ok_or(PublishRefused)?;
        entry.state.add_server_subscriptions(events);
        Ok(())
    }

    /// Queues a keepalive ping behind the connection's pending frames.
    pub fn ping(&self, registration: &Registration) {
        deliver(
            &mut self.entries(),
            registration,
            Batch::ping(),
            None,
            false,
        );
    }

    /// Retires the public socket and returns the same overflow close for its private leg.
    pub(super) fn retire_overflow(
        &self,
        registration: &Registration,
        overflow: Overflow,
    ) -> CloseFrame {
        self.retire_registration(registration, Retirement::Overflow(overflow))
            .close_frame()
            .unwrap_or_else(overflow_frame)
    }

    /// Retires `registration` now, with a close frame that skips the queue.
    pub fn retire_with(&self, registration: &Registration, code: CloseCode, reason: &'static str) {
        let frame = CloseFrame {
            code,
            reason: Utf8Bytes::from_static(reason),
        };
        self.retire_registration(registration, Retirement::Closed(frame));
    }

    /// Ends `registration` in order: its close frame is queued behind the
    /// frames already pending, and the connection leaves the registry at once
    /// so no publication reaches it after this call.
    pub fn close(&self, registration: &Registration, frame: CloseFrame) {
        self.close_with_completion(registration, frame, None);
    }

    fn close_with_completion(
        &self,
        registration: &Registration,
        frame: CloseFrame,
        completion: Option<Completion>,
    ) {
        let mut entries = self.entries();
        if owned(&mut entries, registration).is_none() {
            return;
        }
        entries.remove(&registration.id);
        if let Err((_, completion)) = registration
            .link
            .push(Batch::close(frame.clone()), completion)
        {
            registration
                .link
                .retire(Retirement::Closed(frame), completion);
        }
    }

    /// Registered connections.
    pub fn connection_count(&self) -> usize {
        self.entries().len()
    }

    /// Retires a connection whose peer has gone; it gets no close frame. A registration
    /// the registry no longer holds is already retired or has an ordered close queued,
    /// and that close still reaches the peer.
    pub fn disconnect(&self, registration: &Registration) {
        let mut entries = self.entries();
        if owned(&mut entries, registration).is_some() {
            entries.remove(&registration.id);
            drop(entries);
            registration.link.retire(Retirement::Disconnected, None);
        }
    }

    /// Retires `registration` and returns the first recorded reason. The
    /// registry entry is removed only while this registration still owns it,
    /// so a fresh connection reusing the handle is untouched.
    fn retire_registration(&self, registration: &Registration, reason: Retirement) -> Retirement {
        let mut entries = self.entries();
        if owned(&mut entries, registration).is_some() {
            entries.remove(&registration.id);
        }
        drop(entries);
        registration.link.retire(reason, None)
    }
}

struct RegisteredSender {
    broker: BroadcastBroker,
    registration: Registration,
}

impl WsSender for RegisteredSender {
    fn subscribe_workspace(
        &self,
        workspace_id: &str,
        project_id: Option<&str>,
    ) -> Result<(), WsSendRefused> {
        self.broker
            .subscribe_workspace(
                &self.registration,
                WorkspaceSubscription {
                    workspace_id: workspace_id.to_owned(),
                    project_id: project_id.map(str::to_owned),
                },
            )
            .map_err(|_| WsSendRefused)
    }

    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        self.broker.send_frame(&self.registration, frame, false)
    }

    fn close(&self, code: u16, reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        let (completion, receipt) = oneshot::channel();
        let frame = CloseFrame {
            code: code.into(),
            reason: reason.into(),
        };
        self.broker
            .close_with_completion(&self.registration, frame, Some(completion));
        Box::pin(async move { receipt.await.map_err(|_| WsSendRefused) })
    }
}

/// The family frame publisher over a broker: each publication becomes one batch. A
/// batch larger than a whole connection queue is refused.
#[derive(Clone)]
pub struct BroadcastBrokerPublisher {
    broker: BroadcastBroker,
}

impl BroadcastBrokerPublisher {
    pub fn new(broker: BroadcastBroker) -> Self {
        Self { broker }
    }
}

impl FramePublisher for BroadcastBrokerPublisher {
    fn publish_frames(&self, filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        let batch = Batch::new(frames).map_err(|BatchTooLarge| PublishRefused)?;
        self.broker.publish(filter, &batch);
        Ok(())
    }

    fn subscribe(
        &self,
        connection: WsConnectionId,
        events: Vec<String>,
    ) -> Result<(), PublishRefused> {
        self.broker
            .subscribe(ConnectionId::new(connection.get()), events)
    }
}

impl crate::hold_open_interactions::ConnectionFrames for BroadcastBrokerPublisher {
    fn publish_where(
        &self,
        frame: String,
        selects: &dyn Fn(WsConnectionId) -> bool,
    ) -> Result<(), PublishRefused> {
        let batch = Batch::new(vec![frame]).map_err(|BatchTooLarge| PublishRefused)?;
        self.broker.publish_where(&batch, selects);
        Ok(())
    }
}

async fn write<S>(
    broker: BroadcastBroker,
    registration: Registration,
    sink: S,
    cleanup: impl FnOnce(),
) where
    S: Sink<Message>,
{
    let link = &registration.link;
    let mut sink = pin!(sink);
    let retirement = loop {
        match link.pop() {
            Err(retirement) => break retirement,
            Ok(Some(queued)) => {
                if let Some(retirement) =
                    send_batch(&broker, &registration, sink.as_mut(), queued).await
                {
                    break retirement;
                }
            }
            Ok(None) => {
                tokio::select! {
                    () = link.ready.notified() => {}
                    () = link.retired.notified() => {}
                }
            }
        }
    };
    if let Some(frame) = retirement.close_frame() {
        let completion = link.lock().retirement_completion.take();
        if timeout(CLOSE_TIMEOUT, sink.send(Message::Close(Some(frame))))
            .await
            .is_ok_and(|sent| sent.is_ok())
        {
            acknowledge(completion);
        }
    }
    cleanup();
}

/// Sends one batch in order and returns the retirement this writer caused.
/// A retirement from elsewhere abandons the batch and surfaces at the next
/// `pop`.
async fn send_batch<S>(
    broker: &BroadcastBroker,
    registration: &Registration,
    mut sink: Pin<&mut S>,
    queued: QueuedBatch,
) -> Option<Retirement>
where
    S: Sink<Message>,
{
    let QueuedBatch {
        batch, completion, ..
    } = queued;
    for frame in batch.frames.iter() {
        let message = frame.message();
        let sent = tokio::select! {
            biased;
            () = registration.link.retired.notified() => return None,
            sent = timeout(SEND_TIMEOUT, sink.send(message)) => sent,
        };
        if matches!(frame, Frame::Close(_)) {
            // An ordered close ends the connection whatever the send returned.
            let retirement = broker.retire_registration(registration, Retirement::Disconnected);
            if sent.is_ok_and(|sent| sent.is_ok()) {
                acknowledge(completion);
            }
            return Some(retirement);
        }
        let failure = match sent {
            Ok(Ok(())) => continue,
            Ok(Err(_)) => Retirement::Disconnected,
            Err(_) => Retirement::SendTimeout,
        };
        return Some(broker.retire_registration(registration, failure));
    }
    acknowledge(completion);
    None
}

fn acknowledge(completion: Option<Completion>) {
    if let Some(completion) = completion {
        let _ = completion.send(());
    }
}
