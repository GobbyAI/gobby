//! The results of cached inline calls, shared by one session's hooks
//! (src/gobby/workflows/engine/mcp_injections.py:60-449).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gobby_workflows::engine::mcp_injection_cache::{
    InlineMcpCall, InlineMcpOutcome, LateMcpResult,
};
use serde_json::{Map, Value};
use tokio::sync::watch;
use uuid::Uuid;

/// How long a result may be used (mcp_injections.py:44).
const TTL: Duration = Duration::from_secs(120);
/// The sessions and the calls of each that are kept, least recently used out first
/// (mcp_injections.py:45-46).
const MAX_SESSIONS: usize = 512;
const MAX_PER_SESSION: usize = 16;

/// What makes two calls the same: the session, the tool and the rule's rendered arguments.
#[derive(Clone, PartialEq)]
pub(super) struct CallKey {
    session: Uuid,
    server: String,
    tool: String,
    arguments: Map<String, Value>,
}

impl CallKey {
    pub(super) fn new(session: Uuid, call: &InlineMcpCall) -> Self {
        Self {
            session,
            server: call.server.clone(),
            tool: call.tool.clone(),
            arguments: call.arguments.clone(),
        }
    }
}

/// Values by call, grouped by session; the most recently used session and call are last.
struct Shelf<T>(Vec<(Uuid, Vec<(CallKey, T)>)>);

impl<T> Default for Shelf<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> Shelf<T> {
    fn take_session(&mut self, session: Uuid) -> Vec<(CallKey, T)> {
        let at = self.0.iter().position(|(id, _)| *id == session);
        at.map(|at| self.0.remove(at).1).unwrap_or_default()
    }

    fn take(&mut self, key: &CallKey) -> Option<T> {
        let (_, calls) = self.0.iter_mut().find(|(id, _)| *id == key.session)?;
        let at = calls.iter().position(|(held, _)| held == key)?;
        Some(calls.remove(at).1)
    }

    fn put(&mut self, key: CallKey, value: T) {
        let session = key.session;
        let mut calls = self.take_session(session);
        calls.retain(|(held, _)| *held != key);
        calls.push((key, value));
        if calls.len() > MAX_PER_SESSION {
            calls.remove(0);
        }
        self.0.push((session, calls));
        if self.0.len() > MAX_SESSIONS {
            self.0.remove(0);
        }
    }
}

#[derive(Clone)]
struct Filled {
    result: Value,
    at: Instant,
}

impl Filled {
    fn usable(&self) -> bool {
        self.at.elapsed() <= TTL
    }
}

struct InFlight {
    key: CallKey,
    running: Running,
    /// The call of a hook that stopped waiting, owed the result later.
    abandoned: Option<InlineMcpCall>,
}

#[derive(Default)]
struct State {
    filled: Shelf<Filled>,
    late: Shelf<(InlineMcpCall, Filled)>,
    in_flight: Vec<InFlight>,
}

/// Every session's cached results, the calls that will fill them and the results whose hook
/// stopped waiting.
#[derive(Default)]
pub(in crate::front_door) struct InlineResults(Mutex<State>);

pub(super) enum Lookup {
    Filled(Value),
    /// Another hook's call for the same key is still running.
    Running(Running),
    /// Nothing is held or running: the caller makes the call under `Run`.
    Started(Run, Running),
}

/// A call in flight, as a hook waits for it.
#[derive(Clone)]
pub(super) struct Running {
    ended: watch::Receiver<()>,
    until: Instant,
}

impl Running {
    /// Waits until the call ends, its shared wait is over or `deadline` passes.
    pub(super) async fn wait(mut self, deadline: Instant) {
        let until = tokio::time::Instant::from_std(self.until.min(deadline));
        // The run never sends: its sender closes when it ends.
        let _ = tokio::time::timeout_at(until, self.ended.changed()).await;
    }
}

/// The one run of a call. Dropping it ends the run, so a call that fails, panics or is cancelled
/// leaves nothing in flight.
pub(super) struct Run {
    results: Arc<InlineResults>,
    key: CallKey,
    result: Option<Value>,
    _ended: watch::Sender<()>,
}

impl Run {
    pub(super) fn fill(mut self, result: Value) {
        self.result = Some(result);
    }
}

impl Drop for Run {
    /// Stores the result before the waiting hooks are woken, under the lock that records a hook
    /// giving up: the hook either finds the result or is owed it.
    fn drop(&mut self) {
        let mut state = self.results.state();
        let at = state.in_flight.iter().position(|run| run.key == self.key);
        let abandoned = at.and_then(|at| state.in_flight.swap_remove(at).abandoned);
        let Some(result) = self.result.take() else {
            return;
        };
        let filled = Filled {
            result,
            at: Instant::now(),
        };
        if let Some(call) = abandoned {
            state.late.put(self.key.clone(), (call, filled.clone()));
        }
        state.filled.put(self.key.clone(), filled);
    }
}

impl InlineResults {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The held result of `key`, its running call, or a new run that hooks wait for until
    /// `until`.
    pub(super) fn lookup(self: &Arc<Self>, key: &CallKey, until: Instant) -> Lookup {
        let mut state = self.state();
        if let Some(result) = state.use_filled(key) {
            return Lookup::Filled(result);
        }
        if let Some(run) = state.in_flight.iter().find(|run| run.key == *key) {
            return Lookup::Running(run.running.clone());
        }
        let (sender, ended) = watch::channel(());
        let running = Running { ended, until };
        state.in_flight.push(InFlight {
            key: key.clone(),
            running: running.clone(),
            abandoned: None,
        });
        let run = Run {
            results: Arc::clone(self),
            key: key.clone(),
            result: None,
            _ended: sender,
        };
        Lookup::Started(run, running)
    }

    /// What the hook that waited for `key` is told: the result, that the call goes on and `call`
    /// gets its result later, or that it failed.
    pub(super) fn settle(&self, key: &CallKey, call: &InlineMcpCall) -> InlineMcpOutcome {
        let mut state = self.state();
        if let Some(result) = state.use_filled(key) {
            return InlineMcpOutcome::Succeeded(result);
        }
        match state.in_flight.iter_mut().find(|run| run.key == *key) {
            Some(run) => {
                run.abandoned.get_or_insert_with(|| call.clone());
                InlineMcpOutcome::Pending
            }
            None => InlineMcpOutcome::Failed("the call failed".to_owned()),
        }
    }

    /// Removes and returns the session's late results that are still usable.
    pub(super) fn take_late(&self, session: Uuid) -> Vec<LateMcpResult> {
        let late = self.state().late.take_session(session);
        late.into_iter()
            .filter(|(_, (_, filled))| filled.usable())
            .map(|(_, (call, filled))| LateMcpResult {
                call,
                result: filled.result,
            })
            .collect()
    }
}

impl State {
    /// The usable result of `key`, now the most recently used. It is delivered to this hook, so
    /// a late copy must not follow.
    fn use_filled(&mut self, key: &CallKey) -> Option<Value> {
        let filled = self.filled.take(key).filter(Filled::usable)?;
        self.late.take(key);
        self.filled.put(key.clone(), filled.clone());
        Some(filled.result)
    }
}

#[cfg(test)]
mod tests;
