//! `POST /api/hooks/execute`: the native hook door (Python's `execute_hook`).
//!
//! Order: parse, capability floor, machine check, envelope claim or replay, session
//! admission, then the adapter under one deadline that covers admission and execution.
//! Adapter work goes only through [`AdapterExecutionPort`]; an absent port runs
//! [`UnboundAdapterExecution`], whose typed unavailable answer is never an allow.
//!
//! An answer that waits on a person is held here, after its adapter has ended and outside that
//! deadline. The AGY startup preflight, which Python also runs, stays on the commit 26 readiness
//! list.
//!
//! A hook runs in the write-fence capture its request took at admission, so a revoke while it
//! runs leaves its writes on the admitted epoch. A guarded transaction of that capture refused
//! for ended authority (revoked, or the epoch risen) sets the capture's flag; the door then
//! releases the claim and answers the retry `authority_ended` in place of any result, and the
//! hook starts no further rule tool call or command. Named limits:
//! 1. On a replay, rule tool calls, commands and blocking webhooks may run twice, as after an
//!    evaluation timeout.
//! 2. An epoch raised after the hook's last guarded transaction leaves the flag clear, and the
//!    verdict made under valid authority is answered. Snapshot reads check only a revoke.
//! 3. A refusal on a pool other than the serve pool does not set the flag.
//! 4. A late replay of a turn-begin hook without a provider turn key opens a new turn (#27016).
//! 5. A replay of a worktree creation whose first run created the checkout but whose row write
//!    was refused blocks on the checkout still present (#27016).
//! 6. Worker-op writes (terminal write and terminate, composer wait) run outside the fence.
//! 7. Webhooks and other effects than rule tool calls and commands still start after a refusal;
//!    on a replay they may run twice (limit 1).
//! 8. A task the hook spawns without `FenceCapture::carry` runs outside the capture: its writes
//!    use the pool binding and its refusals do not set the flag.

use std::collections::{HashMap, VecDeque};
use std::future::{Future, poll_fn};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode};
use gobby_core::admission::{self as front_door, Caller};
use gobby_core::family::FamilyContext;
use gobby_core::hook_ledger::{EpochScope, Ledger};
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::session_credential::{SESSION_CREDENTIAL_FIELD, SessionCredential};
use gobby_workflows::engine::driver::AdmissionRelease;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterExecutionPort, AdapterOutcome,
    AdmittedDelivery, PendingHold, UnboundAdapterExecution,
};
use crate::adapters::capabilities::is_tool_decision;
use crate::envelope::{Envelope, EnvelopeError};
use crate::hook_responses as answer;

mod replay;

pub use replay::{REPLAYED_HOLD_REASON, Replay, ReplayOutcome};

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
const ALREADY_PROCESSING: &str = "duplicate envelope already processing";
/// The refusal of a hook another CLI sent; only this one is recorded on the envelope's marker.
const CLAIMANT_MISMATCH: &str = "session_claimant_mismatch";
/// The retry for a hook whose write fence refused it: its lease lifetime's authority ended.
/// Never `adapter_timeout`, on which the hook client lets a tool run.
const AUTHORITY_ENDED: &str = "authority_ended";

/// The door's state: one admission table for the sessions it serves, live and replayed.
#[derive(Default)]
pub struct Door {
    admission: Arc<SessionAdmission>,
}

impl Door {
    /// A door over an admission table the daemon also hands to the gateway's rule pass.
    pub fn new(admission: Arc<SessionAdmission>) -> Self {
        Self { admission }
    }

    /// The table this door admits its sessions through.
    pub fn admission(&self) -> &Arc<SessionAdmission> {
        &self.admission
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
        return answered(answer::graceful(
            &envelope.source,
            &envelope.hook_type,
            "hook-response capability below floor",
        ));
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
    let source = envelope.source.clone();
    let critical = envelope.critical;
    let ledger = Ledger::new(context.home().join("hooks/inbox"));
    let mut pending = match envelope_id {
        None => Pending {
            lease: None,
            worker: None,
            hook_type: hook_type.clone(),
            fence: None,
        },
        Some(id) => match claim_detached(&ledger, id, scope).await {
            Ok(Taken::Owned(mut pending)) => {
                pending.hook_type.clone_from(&hook_type);
                pending
            }
            Ok(Taken::Answered(response)) => return answer::json(StatusCode::OK, &response),
            Ok(Taken::Duplicate { status, reason }) => return answer::duplicate(&status, reason),
            Err(error) => {
                tracing::warn!(target: LOG, "hook envelope claim failed: {error}");
                return answered(answer::exception_before_adapter(
                    &source,
                    &hook_type,
                    critical,
                    &error.to_string(),
                ));
            }
        },
    };
    // The request's capture: a refusal anywhere in its handling ends its authority.
    pending.fence = FenceCapture::current();
    // The claim renews from here, through queued admission, until its worker ends.
    let renewal = pending.lease.as_ref().map(Lease::renewal);

    // Any value counts, as in Python (session_claim.py:40), even one that is not text.
    let agent_run = headers
        .get(AGENT_RUN_HEADER)
        .is_some_and(|run| !run.is_empty());
    // A verified run claims no session, so nothing needs its process. A header alone proves no
    // run, so its process is still read.
    let verified_run = verified_agent
        .as_ref()
        .is_some_and(|agent| agent.agent_run_id.is_some());
    let peer = if verified_run {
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
                pending.release().await;
                tracing::warn!(target: LOG, stage = "session_admission", "retrying hook after adapter timeout");
                return answer::retry("adapter_timeout");
            }
        },
    };
    if !pending.owned().await {
        // Another owner holds the envelope now: answer as its duplicate and run nothing.
        pending.disarm();
        return already_processing();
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
        replayed: false,
        peer,
        scope,
        hub: hub
            .as_deref()
            .ok()
            .and_then(|id| uuid::Uuid::parse_str(id).ok()),
        deadline: deadline.into_std(),
        interaction_authority: parts.extensions.get().cloned(),
        admission: Box::new(AdmissionHandle::of(slot.as_ref())),
    };
    use crate::adapter_execution::{HTTP_OPEN_ADMISSION, OpenHookAdmission};
    let open = parts.extensions.get::<OpenHookAdmission>().copied();
    let execution = HTTP_OPEN_ADMISSION.scope(open, async move { port.execute(delivery).await });
    let Some((_renewal, result)) = run(&mut pending, renewal, slot, execution, deadline).await
    else {
        // The late finalizer releases a refused worker's claim.
        if pending.refused() {
            tracing::warn!(target: LOG, "retrying hook after its authority ended");
            return answer::retry(AUTHORITY_ENDED);
        }
        tracing::warn!(target: LOG, stage = "worker_deadline", "retrying hook after adapter timeout");
        return answer::retry("adapter_timeout");
    };
    settle(result, pending, &source, critical, live.is_some()).await
}

/// What a worker ends with. The claim's renewal comes back with the result, so it outlives the
/// worker until the answer is final.
type Ran = (
    Option<Renewal>,
    Result<AdapterOutcome, AdapterExecutionError>,
);

/// Runs `execution` on a worker that holds the session's `slot`, until `deadline`. `None` leaves
/// the worker in the armed guard, whose drop hands it to its one late finalizer.
async fn run(
    pending: &mut Pending,
    renewal: Option<Renewal>,
    slot: Option<SessionSlot>,
    execution: impl Future<Output = Result<AdapterOutcome, AdapterExecutionError>> + Send + 'static,
    deadline: Instant,
) -> Option<Ran> {
    let fence = pending.fence.clone();
    let worker = pending.worker.insert(tokio::spawn(async move {
        let work = async move {
            let _slot = slot;
            (renewal, execution.await)
        };
        match fence {
            Some(fence) => fence.scope(work).await,
            None => work.await,
        }
    }));
    let joined = tokio::time::timeout_at(deadline, worker).await.ok()?;
    pending.worker = None;
    Some(joined.unwrap_or_else(|error| {
        let message = error.to_string();
        (None, Err(AdapterExecutionError::Failed { message }))
    }))
}

/// The request's claim and worker until the request settles them. Dropped while armed (a
/// timeout, or a request cancelled by its client), it leaves one finalizer: the worker's
/// late settlement when a worker runs, else the claim's release. An answer that waits on a
/// person has no worker any more, so a client that leaves then releases its claim.
struct Pending {
    lease: Option<Lease>,
    worker: Option<JoinHandle<Ran>>,
    hook_type: String,
    /// The write-fence capture the worker runs in; a refusal it records ends the request's
    /// authority.
    fence: Option<FenceCapture>,
}

impl Pending {
    /// Takes the claim for the request to settle itself.
    fn disarm(&mut self) -> Option<Lease> {
        self.worker = None;
        self.lease.take()
    }

    /// Whether a transaction bound by the request's capture was refused for ended authority.
    fn refused(&self) -> bool {
        self.fence.as_ref().is_some_and(FenceCapture::refused)
    }

    /// Releases the claim when authority ended, and returns the retry that answers it.
    async fn ended(&mut self) -> Option<Response<Body>> {
        if !self.refused() {
            return None;
        }
        tracing::warn!(target: LOG, "retrying hook after its authority ended");
        self.release().await;
        Some(answer::retry(AUTHORITY_ENDED))
    }

    /// Whether the claim, if there is one, is still this request's.
    async fn owned(&self) -> bool {
        match &self.lease {
            Some(lease) => lease.owned().await,
            None => true,
        }
    }

    async fn release(&mut self) {
        if let Some(lease) = self.disarm() {
            lease.release().await;
        }
    }

    /// Settles the claim after its refusal record was `written`; nothing is released. The record,
    /// or another owner, holds the marker. A record that was not written leaves the claim
    /// processing until its lease ends, since a release would let a replay run the refused hook.
    async fn refused_with(&mut self, written: std::io::Result<bool>) {
        let Some(lease) = self.disarm() else {
            return;
        };
        if written.is_err() {
            tracing::error!(target: LOG, "hook envelope {} refusal not recorded", lease.id);
        }
    }

    /// Records `response` as the envelope's terminal answer; whether the claim took it.
    async fn finalize(&mut self, response: &Value) -> bool {
        let hook_type = std::mem::take(&mut self.hook_type);
        let Some(lease) = self.disarm() else {
            return true;
        };
        let response = Some(response.clone());
        let stored = lease
            .ledger
            .finalize(&lease.id, &lease.token, response, Some(&hook_type))
            .await;
        stored.unwrap_or_else(|error| {
            tracing::warn!(target: LOG, "failed to finalize hook envelope {}: {error}", lease.id);
            false
        })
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
                runtime.spawn(lease.finalize_late(worker, hook_type, self.fence.take()));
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
    mut pending: Pending,
    source: &str,
    critical: bool,
    live: bool,
) -> Response<Body> {
    // Ended authority outranks every result, a swallowed refusal's allow or block included.
    if let Some(retry) = pending.ended().await {
        return retry;
    }
    match result {
        Ok(mut outcome) => {
            let denies = answer::encodes_denial(&outcome.response);
            if live && !outcome.evaluated && !denies {
                pending.release().await;
                return answer::retry("no_verdict");
            }
            // A denial is final: nobody is asked about it.
            if let Some(hold) = outcome.hold.take().filter(|_| !denies) {
                match held(&hold, &outcome.response).await {
                    Ok(Some(chosen)) => outcome.response = chosen,
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(target: LOG, "retrying hook after its hold failed: {error}");
                        pending.release().await;
                        // Not an adapter timeout: the hook client lets a tool run on that one.
                        return answer::retry("hold_failed");
                    }
                }
                // A hold can last minutes, and its own writes run under the request's capture.
                if let Some(retry) = pending.ended().await {
                    return retry;
                }
                if !pending.owned().await {
                    pending.disarm();
                    return already_processing();
                }
            }
            let mut response =
                processed(&mut pending, outcome.response, outcome.credential.as_ref()).await;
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
            pending.release().await;
            answer::manager_unavailable()
        }
        Err(AdapterExecutionError::AgentRunIdentityPending { .. }) => {
            pending.release().await;
            answer::backpressure("agent_run_identity_pending")
        }
        Err(AdapterExecutionError::DaemonNotReady { .. }) => {
            pending.release().await;
            answer::backpressure("daemon_not_ready")
        }
        Err(AdapterExecutionError::EvaluationTimedOut { .. }) => {
            tracing::warn!(target: LOG, stage = "rule_deadline", "retrying hook after rule evaluation timeout");
            pending.release().await;
            answer::retry("adapter_timeout")
        }
        Err(AdapterExecutionError::Forbidden { code }) => {
            if code == CLAIMANT_MISMATCH
                && let Some(lease) = &pending.lease
            {
                let written = lease.ledger.refuse(&lease.id, &lease.token, code).await;
                pending.refused_with(written).await;
            } else {
                pending.release().await;
            }
            answer::json(StatusCode::FORBIDDEN, &json!({"code": code}))
        }
        Err(
            AdapterExecutionError::InvalidRequest { message }
            | AdapterExecutionError::Failed { message },
        ) => {
            tracing::warn!(target: LOG, "hook execution failed: {message}");
            let failure = answer::exception(source, &pending.hook_type, critical, &message);
            processed(&mut pending, failure, None).await
        }
    }
}

/// The answer a person gave through `hold`; `None` keeps `response`. A panic is caught in place,
/// so a client that leaves still drops the wait itself.
async fn held(
    hold: &PendingHold,
    response: &Map<String, Value>,
) -> Result<Option<Map<String, Value>>, AdapterExecutionError> {
    let mut waiting = pin!(async { hold.0.hold(response).await });
    poll_fn(|context| {
        catch_unwind(AssertUnwindSafe(|| waiting.as_mut().poll(context))).unwrap_or_else(|_| {
            Poll::Ready(Err(AdapterExecutionError::Failed {
                message: "the hold panicked".to_owned(),
            }))
        })
    })
    .await
}

/// Records `response` as the envelope's terminal answer and returns it. The caller alone gets
/// `credential`: it is added after the record, so no replay and no file holds the token
/// (session_claim.py `attach_session_credential`).
async fn processed(
    pending: &mut Pending,
    response: Map<String, Value>,
    credential: Option<&SessionCredential>,
) -> Response<Body> {
    let mut body = Value::Object(response);
    pending.finalize(&body).await;
    if let Some(minted) = credential {
        body[SESSION_CREDENTIAL_FIELD] = json!({
            "token": minted.token,
            "session_id": minted.session_id,
            "project_id": minted.project_id,
        });
    }
    answer::json(StatusCode::OK, &body)
}

/// The answer to a request whose envelope another owner is running.
fn already_processing() -> Response<Body> {
    answer::duplicate("processing", ALREADY_PROCESSING)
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

pub fn adapter_timeout(context: &FamilyContext) -> Duration {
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
    Answered(Value),
    Duplicate {
        status: String,
        reason: &'static str,
    },
}

/// What the claim task hands its caller: a claim inside the guard that settles it, or why the
/// claim was not taken.
enum Taken {
    Owned(Pending),
    /// The envelope's stored terminal answer.
    Answered(Value),
    Duplicate {
        status: String,
        reason: &'static str,
    },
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
                    fence: None,
                }),
                Claimed::Answered(response) => Taken::Answered(response),
                Claimed::Duplicate { status, reason } => Taken::Duplicate { status, reason },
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
        return Ok(Claimed::Answered(response));
    }
    let marker = ledger.marker(id).await?;
    if (marker.is_none() || ledger.clear_stale(id, None).await?)
        && let Some(token) = ledger.claim(id).await?
    {
        return Ok(Claimed::Owned(token));
    }
    let (status, reason) = match marker.as_ref().and_then(|value| value["status"].as_str()) {
        None => ("malformed_marker", "duplicate envelope marker malformed"),
        Some("processing") => ("processing", ALREADY_PROCESSING),
        Some(status) => (status, "duplicate envelope previously processed"),
    };
    Ok(Claimed::Duplicate {
        status: status.to_owned(),
        reason,
    })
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
    /// replay, and a failure releases the claim so a redelivery runs again. So does an answer
    /// that still waits on a person, because no one is left to hold it for.
    async fn finalize_late(
        self,
        worker: JoinHandle<Ran>,
        hook_type: String,
        fence: Option<FenceCapture>,
    ) {
        let ran = worker.await;
        // A worker whose authority ended runs again on redelivery.
        let refused = fence.as_ref().is_some_and(FenceCapture::refused);
        match ran {
            Ok((_renewal, Ok(outcome)))
                if !refused
                    && (outcome.hold.is_none() || answer::encodes_denial(&outcome.response)) =>
            {
                let response = Some(Value::Object(outcome.response));
                if let Err(error) = self
                    .ledger
                    .finalize(&self.id, &self.token, response, Some(&hook_type))
                    .await
                {
                    tracing::warn!(target: LOG, "late hook envelope {} not finalized: {error}", self.id);
                }
            }
            Ok(_) | Err(_) => self.release().await,
        }
    }
}

struct Renewal(JoinHandle<()>);

impl Drop for Renewal {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Per-session admission: a session's hooks take the adapter one at a time. The daemon
/// shares one table between this door and the gateway's rule pass, so one CLI session has
/// one FIFO across both.
///
/// A slot is held by a hook's rule pass and by a gateway policy pass. Nothing that runs
/// inside a hook's rule pass may send a same-session call through the gateway's policy:
/// it would wait on its own session's slot until its deadline. The rule pass's inline MCP
/// calls dispatch below that policy and take no slot (security ruling R23319-C6V3, I1); the
/// chunk that binds them carries the row proving an inline call takes no slot and makes no
/// gateway call.
#[derive(Default)]
pub struct SessionAdmission {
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
    admission: &'a SessionAdmission,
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

/// A session's admission, held until it is dropped: by a hook's worker until its adapter run
/// returns, or by a gateway policy pass until it answers.
pub struct SessionSlot {
    admission: Arc<SessionAdmission>,
    session: String,
    generation: u64,
}

/// The admission handle a delivery carries: the rule pass's early release of its session's
/// slot. It frees the slot only while this delivery still holds it, so a second release, or
/// the worker's end after an early release, gives up nothing. A delivery with no session
/// holds no slot and releases nothing.
struct AdmissionHandle(Option<(Arc<SessionAdmission>, String, u64)>);

impl AdmissionHandle {
    fn of(slot: Option<&SessionSlot>) -> Self {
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

impl SessionAdmission {
    /// Waits for the session's slot until `deadline`. A holder older than two timeouts is
    /// abandoned when a hook arrives or is woken, never at its abandon time, so a hook
    /// queued behind it times out on its own deadline.
    ///
    /// Every spelling of one session UUID shares that session's queue, because callers pass the
    /// id as they received it (the door its header, the gateway its call context); text that is
    /// not a UUID keys its queue as written.
    pub async fn acquire(
        self: &Arc<Self>,
        session: &str,
        timeout: Duration,
        deadline: Instant,
    ) -> Option<SessionSlot> {
        let key =
            uuid::Uuid::parse_str(session).map_or_else(|_| session.to_owned(), |id| id.to_string());
        let session = key.as_str();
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
                    return Some(SessionSlot {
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

impl Drop for SessionSlot {
    fn drop(&mut self) {
        self.admission
            .release_slot(&self.session, self.generation, true);
    }
}

#[cfg(test)]
#[path = "execute/tests.rs"]
mod tests;
