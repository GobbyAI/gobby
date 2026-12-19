//! `POST /api/hooks/execute`: the native hook door (Python's `execute_hook`).
//!
//! Order: parse, capability floor, machine check, envelope claim or replay, session
//! admission, then the adapter under one deadline that covers admission and execution.
//! Adapter work goes only through [`AdapterExecutionPort`]; an absent port runs
//! [`UnboundAdapterExecution`], whose typed unavailable answer is never an allow.
//!
//! The Python steps this door does not run yet (the session-start claim, the AGY startup
//! preflight, hold-open and web-chat approval, and delivery receipts) stay on the commit 26
//! readiness list.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode};
use gobby_core::admission::{self as front_door, Caller};
use gobby_core::family::FamilyContext;
use gobby_core::hook_ledger::{EpochScope, Ledger};
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::route_family::BoxFut;
use gobby_workflows::engine::driver::AdmissionRelease;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use uuid::Uuid;

use crate::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterExecutionPort, AdapterOutcome,
    AdmittedDelivery, UnboundAdapterExecution,
};
use crate::adapters::capabilities::is_tool_decision;
use crate::envelope::{Envelope, EnvelopeError};
use crate::hook_responses as answer;

const ENVELOPE_HEADER: &str = "x-gobby-envelope-id";
const SESSION_HEADER: &str = "x-gobby-session-id";
const AGENT_RUN_HEADER: &str = "x-gobby-agent-run-id";
const LIVE_HEADER: &str = "x-gobby-live-decision-id";
const RESPONSE_CAPABILITY: &str = "hook-response.v1";
const SUPPORTED_SOURCES: &str = "claude, grok, codex, droid, agy, git";
const TIMEOUT_KEY: &str = "hooks.adapter_timeout";
/// `HookTimeoutConfig.adapter_timeout`'s default.
const DEFAULT_TIMEOUT_SECONDS: f64 = 26.0;
/// A holder older than this many adapter timeouts is abandoned (`ADMISSION_ABANDON_TIMEOUTS`).
const ABANDON_TIMEOUTS: u32 = 2;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const RENEW_INTERVAL: Duration = Duration::from_secs(5);
const LOG: &str = "gobby.hooks";

/// The door's state: one admission table for the sessions it serves, live and replayed.
#[derive(Default)]
pub struct Door {
    admission: Arc<Admission>,
}

/// One inbox envelope the hub runs without a request.
pub struct Replay<'a> {
    pub ledger: &'a Ledger,
    pub envelope_id: &'a str,
    pub envelope: &'a Value,
    /// This hub, the only machine a replay is local to.
    pub hub: Uuid,
    /// The session whose admission the replay waits in, behind that session's live hooks.
    pub session: Option<Uuid>,
    /// Bounds admission and execution together, as for a live hook.
    pub timeout: Duration,
}

/// How a replay ended, in the terms the inbox drain settles its file by.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplayOutcome {
    /// The envelope's terminal answer is recorded.
    Settled,
    /// Another owner holds the envelope's claim.
    Duplicate,
    /// The envelope is not this hub's.
    MachineMismatch,
    /// Admission or execution ran out of time; the session's later envelopes wait.
    AdapterTimeout,
    /// Nothing is recorded and the envelope stays.
    Failed,
}

/// Why a replayed hook that asks for an approval is denied: no one is there to answer it.
pub const REPLAYED_HOLD_REASON: &str =
    "Approval was not asked: this hook was replayed from the inbox.";

impl Door {
    /// Runs one inbox envelope through the claim, admission and settlement of a live hook.
    /// `run` executes the delivery built for it, which carries no agent, peer or key. Unbound:
    /// nothing is claimed or run.
    pub async fn replay<F>(&self, _replay: Replay<'_>, _run: F) -> ReplayOutcome
    where
        F: FnOnce(
                AdmittedDelivery,
            ) -> BoxFut<'static, Result<AdapterOutcome, AdapterExecutionError>>
            + Send,
    {
        ReplayOutcome::Failed
    }
}

/// Answers one hook delivery.
pub async fn serve(context: &FamilyContext, door: &Door, request: Request) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let Ok(bytes) = to_bytes(body, MAX_BODY_BYTES).await else {
        return answer::detail(StatusCode::BAD_REQUEST, "JSON object required");
    };
    let wire: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let headers = &parts.headers;
    let envelope_header = header(headers, ENVELOPE_HEADER);
    let envelope_id = envelope_header.map(str::trim).filter(|id| !id.is_empty());
    let parsed = Envelope::parse(&wire);
    // The envelope's shape is refused before a live decision is checked, and its fields after.
    if let Err(error @ (EnvelopeError::InvalidObject | EnvelopeError::UnsupportedVersion)) = &parsed
    {
        return refusal(error, &wire);
    }
    let live = header(headers, LIVE_HEADER);
    if let Some(live_id) = live {
        let decision = matches!(
            (wire["source"].as_str(), wire["hook_type"].as_str()),
            (Some(source), Some(hook_type)) if is_tool_decision(source, hook_type)
        );
        if envelope_id.is_some() || !canonical_uuid(live_id) || !decision {
            return answer::detail(StatusCode::BAD_REQUEST, "Invalid live decision request");
        }
    }
    let envelope = match parsed {
        Ok(envelope) => envelope,
        Err(error) => return refusal(&error, &wire),
    };
    if envelope.response_capability != RESPONSE_CAPABILITY {
        tracing::warn!(target: LOG, "rejecting hook below hook-response capability floor");
        return answered(answer::graceful("hook-response capability below floor"));
    }
    let hub = read_machine_id_from_home(context.home());
    let caller = context.caller(&parts);
    let (verified_agent, key_machine) = match front_door::of(&parts) {
        front_door::Admission::Admitted(Caller::Agent(claims)) => (Some(claims.clone()), None),
        front_door::Admission::Admitted(Caller::ApiKey { machine_id, .. }) => {
            (None, Some(machine_id.clone()))
        }
        _ => (None, None),
    };
    // An agent token carries no key identity, so the scope alone would take its envelope's
    // word for the hub. Only a token minted on the hub delivers here.
    if let Some(agent) = &verified_agent
        && hub.as_deref().ok() != Some(agent.machine_id.as_str())
    {
        return answer::machine_mismatch();
    }
    let scope = match EpochScope::admit(
        envelope.input_data["machine_id"].as_str(),
        caller.as_ref().map(|identity| identity.machine_id.as_str()),
        hub.as_deref(),
    ) {
        Ok(scope) => scope,
        Err(_) => return answer::machine_mismatch(),
    };

    let hook_type = envelope.hook_type.clone();
    let critical = envelope.critical;
    let ledger = Ledger::new(context.home().join("hooks/inbox"));
    let mut pending = match envelope_id {
        None => Pending {
            lease: None,
            worker: None,
            hook_type: hook_type.clone(),
        },
        Some(id) => match claim_detached(&ledger, id, scope).await {
            Ok(Taken::Owned(mut pending)) => {
                pending.hook_type.clone_from(&hook_type);
                pending
            }
            Ok(Taken::Answer(response)) => return response,
            Err(error) => {
                tracing::warn!(target: LOG, "hook envelope claim failed: {error}");
                return answered(answer::exception(&hook_type, critical, &error.to_string()));
            }
        },
    };
    // The claim renews from here, through queued admission, until its worker ends.
    let renewal = pending.lease.as_ref().map(Lease::renewal);

    // Any value counts, as in Python (session_claim.py:40), even one that is not text. An
    // agent run claims no session, so nothing needs its process.
    let agent_run = headers
        .get(AGENT_RUN_HEADER)
        .is_some_and(|run| !run.is_empty());
    let peer = if agent_run {
        None
    } else {
        front_door::verified_socket_peer(&parts).await
    };

    let session = header(headers, SESSION_HEADER)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let timeout = adapter_timeout(context);
    let deadline = Instant::now() + timeout;
    let slot = match &session {
        None => None,
        Some(session) => match door.admission.acquire(session, timeout, deadline).await {
            Some(slot) => Some(slot),
            None => {
                release(pending.disarm()).await;
                return answer::retry("adapter_timeout");
            }
        },
    };
    if let Some(lease) = &pending.lease
        && !lease.owned().await
    {
        // Another owner holds the envelope now: answer as its duplicate and run nothing.
        pending.disarm();
        return answer::duplicate("processing", "duplicate envelope already processing");
    }

    let port: Arc<dyn AdapterExecution> = match context.extension::<AdapterExecutionPort>() {
        Some(port) => Arc::clone(&port.0),
        None => Arc::new(UnboundAdapterExecution),
    };
    let delivery = AdmittedDelivery {
        envelope,
        admitted_header: envelope_header.map(str::to_owned),
        live_decision_id: live.map(str::to_owned),
        platform_session_id: session,
        verified_agent,
        key_machine,
        agent_run,
        peer,
        scope,
        hub: hub
            .as_deref()
            .ok()
            .and_then(|id| uuid::Uuid::parse_str(id).ok()),
        deadline: deadline.into_std(),
        admission: Box::new(AdmissionHandle::of(slot.as_ref())),
    };
    let worker = pending.worker.insert(tokio::spawn(async move {
        let _renewal = renewal;
        let _slot = slot;
        port.execute(delivery).await
    }));
    let Ok(joined) = tokio::time::timeout_at(deadline, worker).await else {
        // Dropping the armed guard hands the worker to its one late finalizer.
        drop(pending);
        tracing::warn!(target: LOG, "retrying hook after adapter timeout");
        return answer::retry("adapter_timeout");
    };
    let claim = pending.disarm();
    let result = joined.unwrap_or_else(|error| {
        Err(AdapterExecutionError::Failed {
            message: error.to_string(),
        })
    });
    settle(result, claim, &hook_type, critical, live.is_some()).await
}

/// The request's claim and worker until the request settles them. Dropped while armed (a
/// timeout, or a request cancelled by its client), it leaves one finalizer: the worker's
/// late settlement when a worker runs, else the claim's release.
struct Pending {
    lease: Option<Lease>,
    worker: Option<JoinHandle<Result<AdapterOutcome, AdapterExecutionError>>>,
    hook_type: String,
}

impl Pending {
    /// Takes the claim for the request to settle itself.
    fn disarm(&mut self) -> Option<Lease> {
        self.worker = None;
        self.lease.take()
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let Some(lease) = self.lease.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(target: LOG, "hook envelope {} left to its lease: no runtime", lease.id);
            return;
        };
        match self.worker.take() {
            Some(worker) => {
                let hook_type = std::mem::take(&mut self.hook_type);
                runtime.spawn(lease.finalize_late(worker, hook_type));
            }
            None => {
                runtime.spawn(lease.release());
            }
        }
    }
}

/// The in-time answer to one adapter run. Every error class is named, so `Unavailable`
/// can never reach an allowing arm.
async fn settle(
    result: Result<AdapterOutcome, AdapterExecutionError>,
    claim: Option<Lease>,
    hook_type: &str,
    critical: bool,
    live: bool,
) -> Response<Body> {
    match result {
        Ok(outcome) => {
            let denies = answer::encodes_denial(&outcome.response);
            if live && !outcome.evaluated && !denies {
                release(claim).await;
                return answer::retry("no_verdict");
            }
            let mut response = processed(claim, outcome.response, hook_type).await;
            if live {
                response.headers_mut().insert(
                    answer::VERDICT_HEADER,
                    HeaderValue::from_static("evaluated"),
                );
            }
            response
        }
        Err(AdapterExecutionError::Unavailable { message }) => {
            tracing::warn!(target: LOG, "hook adapter execution unavailable: {message}");
            release(claim).await;
            answer::manager_unavailable()
        }
        Err(AdapterExecutionError::AgentRunIdentityPending { .. }) => {
            release(claim).await;
            answer::backpressure("agent_run_identity_pending")
        }
        Err(AdapterExecutionError::DaemonNotReady { .. }) => {
            release(claim).await;
            answer::backpressure("daemon_not_ready")
        }
        Err(AdapterExecutionError::EvaluationTimedOut { message }) => {
            tracing::warn!(target: LOG, "retrying hook after rule evaluation timeout: {message}");
            release(claim).await;
            answer::retry("adapter_timeout")
        }
        Err(AdapterExecutionError::Forbidden { code }) => {
            release(claim).await;
            answer::json(StatusCode::FORBIDDEN, &json!({"code": code}))
        }
        Err(
            AdapterExecutionError::InvalidRequest { message }
            | AdapterExecutionError::Failed { message },
        ) => {
            tracing::warn!(target: LOG, "hook execution failed: {message}");
            processed(
                claim,
                answer::exception(hook_type, critical, &message),
                hook_type,
            )
            .await
        }
    }
}

/// Records `response` as the envelope's terminal answer and returns it.
async fn processed(
    claim: Option<Lease>,
    response: Map<String, Value>,
    hook_type: &str,
) -> Response<Body> {
    let body = Value::Object(response);
    if let Some(lease) = claim
        && let Err(error) = lease
            .ledger
            .finalize(&lease.id, &lease.token, Some(body.clone()), Some(hook_type))
            .await
    {
        tracing::warn!(target: LOG, "failed to finalize hook envelope {}: {error}", lease.id);
    }
    answer::json(StatusCode::OK, &body)
}

async fn release(claim: Option<Lease>) {
    if let Some(lease) = claim {
        lease.release().await;
    }
}

/// A 200 answer the ledger does not record.
fn answered(body: Map<String, Value>) -> Response<Body> {
    answer::json(StatusCode::OK, &Value::Object(body))
}

fn refusal(error: &EnvelopeError, wire: &Value) -> Response<Body> {
    let message = match error {
        EnvelopeError::MissingHookType => "hook_type required".to_owned(),
        EnvelopeError::MissingSource => "source required".to_owned(),
        EnvelopeError::UnsupportedSource => format!(
            "Unsupported source: {}. Supported: {SUPPORTED_SOURCES}",
            python_str(&wire["source"])
        ),
        EnvelopeError::InvalidObject => "JSON object required".to_owned(),
        EnvelopeError::UnsupportedVersion => format!(
            "Unsupported schema_version: {}. Supported: 1",
            python_str(&wire["schema_version"])
        ),
    };
    answer::detail(StatusCode::BAD_REQUEST, &message)
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Python's `str(UUID(value)) == value`.
fn canonical_uuid(value: &str) -> bool {
    uuid::Uuid::parse_str(value).is_ok_and(|id| id.hyphenated().to_string() == value)
}

/// Python's `f"{value}"` for the scalar values a refusal names.
fn python_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn adapter_timeout(context: &FamilyContext) -> Duration {
    let seconds = context
        .config_epoch()
        .active_values
        .get(TIMEOUT_KEY)
        .and_then(Value::as_f64)
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .unwrap_or(DEFAULT_TIMEOUT_SECONDS);
    Duration::from_secs_f64(seconds)
}

enum Claimed {
    Owned(String),
    Answer(Response<Body>),
}

/// What the claim task hands the request: a claim inside the guard that settles it, or the
/// answer for a claim not taken.
enum Taken {
    Owned(Pending),
    Answer(Response<Body>),
}

/// Runs [`claim_or_replay`] on a task of its own. Ledger writes finish on a blocking thread
/// even when the request is dropped, so a claim taken for a request that is gone would
/// otherwise outlive it while its owner process lives. The claim travels inside its
/// [`Pending`] guard: a value no request receives, unsent or unread, drops that guard, which
/// releases the claim, and a request that receives it adopts the guard.
async fn claim_detached(ledger: &Ledger, id: &str, scope: EpochScope) -> std::io::Result<Taken> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let (ledger, id) = (ledger.clone(), id.to_owned());
    tokio::spawn(async move {
        let taken = claim_or_replay(&ledger, &id, scope)
            .await
            .map(|claimed| match claimed {
                // With no worker, dropping this guard only releases the claim, so its hook
                // type stays empty until the request that receives it sets it.
                Claimed::Owned(token) => Taken::Owned(Pending {
                    lease: Some(Lease { ledger, id, token }),
                    worker: None,
                    hook_type: String::new(),
                }),
                Claimed::Answer(response) => Taken::Answer(response),
            });
        // An unsent value comes back here and drops; an unread one drops with the channel.
        drop(sender.send(taken));
    });
    receiver
        .await
        .unwrap_or_else(|_| Err(std::io::Error::other("hook envelope claim task ended")))
}

/// Claims the envelope, or answers its replay or its duplicate refusal.
async fn claim_or_replay(ledger: &Ledger, id: &str, scope: EpochScope) -> std::io::Result<Claimed> {
    if let Some(token) = ledger.claim(id).await? {
        return Ok(Claimed::Owned(token));
    }
    if let Some(response) = ledger
        .terminal_response_for_machine(id, scope.machine(), None)
        .await?
    {
        return Ok(Claimed::Answer(answer::json(StatusCode::OK, &response)));
    }
    let marker = ledger.marker(id).await?;
    if (marker.is_none() || ledger.clear_stale(id, None).await?)
        && let Some(token) = ledger.claim(id).await?
    {
        return Ok(Claimed::Owned(token));
    }
    let (status, reason) = match marker.as_ref().and_then(|value| value["status"].as_str()) {
        None => ("malformed_marker", "duplicate envelope marker malformed"),
        Some("processing") => ("processing", "duplicate envelope already processing"),
        Some(status) => (status, "duplicate envelope previously processed"),
    };
    Ok(Claimed::Answer(answer::duplicate(status, reason)))
}

/// The processing claim this request took on its envelope.
struct Lease {
    ledger: Ledger,
    id: String,
    token: String,
}

impl Lease {
    /// Keeps the claim alive while the worker runs; dropping it stops the renewal.
    fn renewal(&self) -> Renewal {
        let (ledger, id, token) = (self.ledger.clone(), self.id.clone(), self.token.clone());
        Renewal(tokio::spawn(async move {
            let mut interval = tokio::time::interval(RENEW_INTERVAL);
            loop {
                interval.tick().await;
                match ledger.renew(&id, &token).await {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => {
                        tracing::warn!(target: LOG, "hook envelope {id} renewal failed: {error}");
                        break;
                    }
                }
            }
        }))
    }

    /// Whether this request still owns the envelope; renewing proves it.
    async fn owned(&self) -> bool {
        match self.ledger.renew(&self.id, &self.token).await {
            Ok(owned) => owned,
            Err(error) => {
                tracing::warn!(target: LOG, "hook envelope {} ownership check failed: {error}", self.id);
                false
            }
        }
    }

    async fn release(self) {
        if let Err(error) = self.ledger.release(&self.id, &self.token).await {
            tracing::warn!(target: LOG, "failed to release hook envelope {}: {error}", self.id);
        }
    }

    /// The one finalizer of a worker that outlived its request: an answer is recorded for
    /// replay, and a failure releases the claim so a redelivery runs again.
    async fn finalize_late(
        self,
        worker: JoinHandle<Result<AdapterOutcome, AdapterExecutionError>>,
        hook_type: String,
    ) {
        match worker.await {
            Ok(Ok(outcome)) => {
                let response = Some(Value::Object(outcome.response));
                if let Err(error) = self
                    .ledger
                    .finalize(&self.id, &self.token, response, Some(&hook_type))
                    .await
                {
                    tracing::warn!(target: LOG, "late hook envelope {} not finalized: {error}", self.id);
                }
            }
            Ok(Err(_)) | Err(_) => self.release().await,
        }
    }
}

struct Renewal(JoinHandle<()>);

impl Drop for Renewal {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Per-session admission: a session's hooks take the adapter one at a time.
#[derive(Default)]
struct Admission {
    state: Mutex<Sessions>,
}

#[derive(Default)]
struct Sessions {
    next_generation: u64,
    by_id: HashMap<String, Session>,
}

#[derive(Default)]
struct Session {
    holder: Option<Holder>,
    /// The abandoned worker still running, if any. While one runs the current holder is
    /// never abandoned, so one session cannot take every worker.
    abandoned: Option<u64>,
    waiters: VecDeque<Arc<Waiter>>,
}

impl Session {
    fn is_idle(&self) -> bool {
        self.holder.is_none() && self.abandoned.is_none() && self.waiters.is_empty()
    }

    fn wake_next(&mut self, now: Instant) {
        if self.holder.is_some() {
            return;
        }
        while self
            .waiters
            .front()
            .is_some_and(|head| head.deadline <= now)
        {
            self.waiters.pop_front();
        }
        if let Some(head) = self.waiters.front() {
            head.ready.notify_one();
        }
    }
}

struct Waiter {
    deadline: Instant,
    ready: Notify,
}

/// Owns a queue entry even if the request is dropped after notification.
struct Waiting<'a> {
    admission: &'a Admission,
    session: &'a str,
    waiter: Option<Arc<Waiter>>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let Some(waiter) = &self.waiter else {
            return;
        };
        let mut sessions = self
            .admission
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = sessions.by_id.get_mut(self.session) else {
            return;
        };
        let was_head = entry
            .waiters
            .front()
            .is_some_and(|head| Arc::ptr_eq(head, waiter));
        entry.waiters.retain(|queued| !Arc::ptr_eq(queued, waiter));
        if was_head {
            entry.wake_next(Instant::now());
        }
        if entry.is_idle() {
            sessions.by_id.remove(self.session);
        }
    }
}

struct Holder {
    generation: u64,
    abandon_at: Instant,
}

/// A session's admission, held by the worker until its adapter run returns.
struct Slot {
    admission: Arc<Admission>,
    session: String,
    generation: u64,
}

/// The admission handle a delivery carries: the rule pass's early release of its session's
/// slot. It frees the slot only while this delivery still holds it, so a second release, or
/// the worker's end after an early release, gives up nothing. A delivery with no session
/// holds no slot and releases nothing.
struct AdmissionHandle(Option<(Arc<Admission>, String, u64)>);

impl AdmissionHandle {
    fn of(slot: Option<&Slot>) -> Self {
        Self(slot.map(|slot| {
            (
                Arc::clone(&slot.admission),
                slot.session.clone(),
                slot.generation,
            )
        }))
    }
}

impl AdmissionRelease for AdmissionHandle {
    fn release(&mut self) {
        let Some((admission, session, generation)) = self.0.take() else {
            return;
        };
        admission.release_slot(&session, generation, false);
    }
}

impl Admission {
    /// Waits for the session's slot until `deadline`. A holder older than two timeouts is
    /// abandoned when a hook arrives or is woken, never at its abandon time, so a hook
    /// queued behind it times out on its own deadline.
    async fn acquire(
        self: &Arc<Self>,
        session: &str,
        timeout: Duration,
        deadline: Instant,
    ) -> Option<Slot> {
        let mut waiting = Waiting {
            admission: self,
            session,
            waiter: None,
        };
        loop {
            let waiter = {
                let mut sessions = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                let generation = sessions.next_generation;
                let now = Instant::now();
                if now >= deadline {
                    return None;
                }
                let entry = sessions.by_id.entry(session.to_owned()).or_default();
                if let Some(holder) = &entry.holder
                    && entry.abandoned.is_none()
                    && now >= holder.abandon_at
                {
                    tracing::error!(target: LOG, "abandoned wedged hook adapter worker");
                    entry.abandoned = Some(holder.generation);
                    entry.holder = None;
                }
                entry.wake_next(now);
                let first = match (entry.waiters.front(), &waiting.waiter) {
                    (None, None) => true,
                    (Some(head), Some(waiter)) => Arc::ptr_eq(head, waiter),
                    _ => false,
                };
                if entry.holder.is_none() && first {
                    if waiting.waiter.take().is_some() {
                        entry.waiters.pop_front();
                    }
                    entry.holder = Some(Holder {
                        generation,
                        abandon_at: now + timeout * ABANDON_TIMEOUTS,
                    });
                    sessions.next_generation += 1;
                    return Some(Slot {
                        admission: Arc::clone(self),
                        session: session.to_owned(),
                        generation,
                    });
                }
                Arc::clone(waiting.waiter.get_or_insert_with(|| {
                    let waiter = Arc::new(Waiter {
                        deadline,
                        ready: Notify::new(),
                    });
                    entry.waiters.push_back(Arc::clone(&waiter));
                    waiter
                }))
            };
            if tokio::time::timeout_at(deadline, waiter.ready.notified())
                .await
                .is_err()
            {
                return None;
            }
        }
    }

    fn release_slot(&self, session: &str, generation: u64, worker_exited: bool) {
        let mut sessions = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = sessions.by_id.get_mut(session) else {
            return;
        };
        if entry
            .holder
            .as_ref()
            .is_some_and(|holder| holder.generation == generation)
        {
            entry.holder = None;
            entry.wake_next(Instant::now());
        } else if worker_exited && entry.abandoned == Some(generation) {
            entry.abandoned = None;
        }
        if entry.is_idle() {
            sessions.by_id.remove(session);
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.admission
            .release_slot(&self.session, self.generation, true);
    }
}

#[cfg(test)]
#[path = "execute/tests.rs"]
mod tests;
