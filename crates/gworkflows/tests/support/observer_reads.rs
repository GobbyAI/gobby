//! Red 9b: test-owned mirror of the node-aware observer read seam. Every read is scripted and
//! recorded; nothing opens a file, a socket, a subprocess or a database.

use std::sync::{Arc, Mutex};

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::lifecycle_fixtures::{
    ObservationKind, ObserverResult, Observers, ScriptedObservers, hook,
};

/// A read's outcome: the value, an absent row or file, or a read that failed.
#[derive(Debug, Clone, PartialEq)]
pub enum Read<T> {
    Available(T),
    Missing,
    Unavailable,
}

/// The stored session fields the observers read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionRow {
    pub session_type: String,
    pub chat_mode: Option<String>,
    pub transcript_path: Option<String>,
    pub context_used_tokens: Option<i64>,
    pub context_window: Option<i64>,
}

/// The context-handoff configuration section; `None` fields take Python's defaults
/// (observer_context_usage.py:21-29).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContextConfig {
    pub warn_tokens: Option<i64>,
    pub block_tokens: Option<i64>,
    pub small_window_tokens: Option<i64>,
    pub small_window_warn_ratio: Option<f64>,
    pub small_window_block_ratio: Option<f64>,
    pub extended_window_tokens: Option<i64>,
    pub extended_warn_tokens: Option<i64>,
    pub extended_block_tokens: Option<i64>,
    pub warn_every_tool_calls: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ReadCall {
    Session,
    TerminalLive,
    /// The stored transcript path exactly as recorded, and an optional tail bound in bytes.
    Transcript {
        path: String,
        tail: Option<u64>,
    },
}

pub trait ObserverReads: Send + Sync {
    fn session<'a>(&'a self, session_id: Uuid) -> BoxFut<'a, Read<SessionRow>>;
    fn terminal_live<'a>(&'a self, session_id: Uuid) -> BoxFut<'a, Read<bool>>;
    fn transcript<'a>(&'a self, path: &'a str, tail: Option<u64>) -> BoxFut<'a, Read<String>>;
    fn context_config(&self) -> Option<ContextConfig>;
}

pub struct ScriptedReads {
    pub session: Read<SessionRow>,
    pub terminal_live: Read<bool>,
    pub transcript: Read<String>,
    pub config: Option<ContextConfig>,
    pub calls: Mutex<Vec<ReadCall>>,
    /// Every session id a read was asked for, in order.
    pub asked: Mutex<Vec<Uuid>>,
}

impl Default for ScriptedReads {
    fn default() -> Self {
        Self {
            session: Read::Missing,
            terminal_live: Read::Missing,
            transcript: Read::Missing,
            config: None,
            calls: Mutex::new(Vec::new()),
            asked: Mutex::new(Vec::new()),
        }
    }
}

impl ScriptedReads {
    pub fn calls(&self) -> Vec<ReadCall> {
        self.calls.lock().expect("fixture read calls").clone()
    }

    pub fn asked_ids(&self) -> Vec<Uuid> {
        self.asked.lock().expect("fixture asked ids").clone()
    }

    fn record(&self, call: ReadCall) {
        self.calls.lock().expect("fixture read calls").push(call);
    }

    fn ask(&self, session_id: Uuid) {
        self.asked
            .lock()
            .expect("fixture asked ids")
            .push(session_id);
    }
}

impl ObserverReads for ScriptedReads {
    fn session<'a>(&'a self, session_id: Uuid) -> BoxFut<'a, Read<SessionRow>> {
        Box::pin(async move {
            self.ask(session_id);
            self.record(ReadCall::Session);
            self.session.clone()
        })
    }

    fn terminal_live<'a>(&'a self, session_id: Uuid) -> BoxFut<'a, Read<bool>> {
        Box::pin(async move {
            self.ask(session_id);
            self.record(ReadCall::TerminalLive);
            self.terminal_live.clone()
        })
    }

    fn transcript<'a>(&'a self, path: &'a str, tail: Option<u64>) -> BoxFut<'a, Read<String>> {
        Box::pin(async move {
            self.record(ReadCall::Transcript {
                path: path.into(),
                tail,
            });
            self.transcript.clone()
        })
    }

    fn context_config(&self) -> Option<ContextConfig> {
        self.config.clone()
    }
}

/// Green binds the native six observers over this read seam.
pub fn observers(_reads: Arc<dyn ObserverReads>) -> Arc<dyn Observers> {
    Arc::new(ScriptedObservers::default())
}

pub fn event(kind: HookEventType, source: SessionSource, data: Value) -> HookEvent {
    let mut event = hook(kind);
    event.source = source;
    event.data = data.as_object().cloned().expect("fixture object");
    event
}

/// The verified driver session id the fixed-id helper hands every observer.
pub const FIXTURE_SESSION: Uuid = Uuid::from_u128(502);

/// Run one observer kind against a scripted read set, with the fixture session id.
pub async fn observe(
    reads: ScriptedReads,
    kind: ObservationKind,
    event: &HookEvent,
    variables: &Map<String, Value>,
) -> (ObserverResult, Vec<ReadCall>) {
    let (result, calls, _) = observe_as(reads, kind, event, variables, Some(FIXTURE_SESSION)).await;
    (result, calls)
}

/// Run one observer kind with an explicit verified session id; also returns the ids asked.
pub async fn observe_as(
    reads: ScriptedReads,
    kind: ObservationKind,
    event: &HookEvent,
    variables: &Map<String, Value>,
    session_id: Option<Uuid>,
) -> (ObserverResult, Vec<ReadCall>, Vec<Uuid>) {
    let reads = Arc::new(reads);
    let result = observers(reads.clone())
        .observe(kind, event, variables, session_id)
        .await;
    (result, reads.calls(), reads.asked_ids())
}

pub fn changed(entries: Value) -> ObserverResult {
    ObserverResult::Changed(entries.as_object().cloned().expect("fixture object"))
}
