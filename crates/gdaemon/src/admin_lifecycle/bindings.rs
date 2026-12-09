//! The bindings of the admin ports that read the worker, and the native cookie binding.
//!
//! Each worker binding fails closed: an answer it cannot read, a missed wait and a worker that
//! is not serving are all [`PortUnavailable`], the typed 503, and never an admission.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::http::header::COOKIE;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use futures_util::future::BoxFuture;
use gobby_core::admission::Admission;
use gobby_core::break_glass;
use http_body_util::{BodyExt as _, Empty, Limited};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep_until, timeout};

use super::admission::Caller;
use super::ports::{
    CookiePort, ManagedActivationPort, ManagedRequest, ManagedVerdict, Notice, NoticePort,
    PortUnavailable, ProtectedRunsPort, StartProofPort,
};
use crate::front_door::admission::SIGNED_HEADERS;
use crate::front_door::admission::cookie::SessionCookieVerifier;
use crate::lifecycle::stop::budget::NOTICE;
use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::{OpError, WorkerOps};

/// The worker op that decides managed activation.
const MANAGED_OP: &str = "admit_managed_activation";
/// The error a warning names when the worker's reply is not one the binding reads.
const MALFORMED_REPLY: &str = "malformed_reply";
/// The Rust wait for the worker's managed activation answer.
const MANAGED_WAIT: Duration = Duration::from_secs(5);
/// The op's own budget, inside [`MANAGED_WAIT`].
const MANAGED_BUDGET_MS: u64 = 4500;
/// The protected-runs read, its body included.
pub(crate) const RUNS_WAIT: Duration = Duration::from_secs(5);
const RUNS_LIMIT: usize = 1024 * 1024;
/// The Rust wait for the start proof's begin and for each poll, which both return at once.
const PROOF_CALL: Duration = Duration::from_secs(1);
const PROOF_POLL: Duration = Duration::from_millis(250);
/// The whole start proof: Python's 60 s probe and its reply.
const PROOF_BOUND: Duration = Duration::from_secs(62);
const PROOF_LATE: &str = "start proof did not finish within 60s";
const PROOF_MISSED: &str =
    "start proof call was written and missed its 1s wait; the worker is retired";
const PROOF_CLOSED: &str = "start proof is unavailable: the worker channel is closed or stopping";

/// The class A cookie, read by the front door's own verifier.
pub struct SessionCookies(Option<Arc<SessionCookieVerifier>>);

impl SessionCookies {
    pub fn new(verifier: Option<Arc<SessionCookieVerifier>>) -> Self {
        Self(verifier)
    }
}

impl CookiePort for SessionCookies {
    fn session_live(&self, cookie: &str) -> BoxFuture<'_, Result<bool, PortUnavailable>> {
        let cookie = cookie.to_owned();
        Box::pin(async move {
            let verifier = self.0.as_ref().ok_or(PortUnavailable)?;
            match verifier.verify(&cookie).await {
                Admission::Admitted(_) => Ok(true),
                Admission::Rejected(refusal) if refusal.status == StatusCode::UNAUTHORIZED => {
                    Ok(false)
                }
                _ => Err(PortUnavailable),
            }
        })
    }
}

/// Managed activation, decided by the worker's `admit_managed_activation`.
pub struct WorkerManagedActivation<C = WorkerLink>(WorkerOps<C>);

impl<C: WorkerChannel + Send + 'static> WorkerManagedActivation<C> {
    pub fn new(ops: WorkerOps<C>) -> Self {
        Self(ops)
    }
}

impl<C: WorkerChannel + Send + 'static> ManagedActivationPort for WorkerManagedActivation<C> {
    fn admit(
        &self,
        request: ManagedRequest,
    ) -> BoxFuture<'_, Result<ManagedVerdict, PortUnavailable>> {
        let params = managed_params(request);
        Box::pin(async move {
            let deadline = Instant::now() + MANAGED_WAIT;
            // The caller's credential is what the worker is proving, so its missed wait must
            // not replace the worker.
            let reply = self
                .0
                .invoke_unadmitted(MANAGED_OP, params, deadline)
                .await
                .map_err(|error| managed_unavailable(op_error_kind(&error)))?;
            managed_verdict(reply).map_err(|_| managed_unavailable(MALFORMED_REPLY))
        })
    }
}

/// Warn that managed admission is unavailable, naming the op and the error kind only: never
/// the request, its credential or the worker's message.
fn managed_unavailable(error: &'static str) -> PortUnavailable {
    tracing::warn!(
        target: "gobby.daemon",
        op = MANAGED_OP,
        error,
        "managed admission unavailable"
    );
    PortUnavailable
}

/// The kind of an op error, for a log line: never the worker's message.
fn op_error_kind(error: &OpError) -> &'static str {
    match error {
        OpError::NotServing => "not_serving",
        OpError::UnknownCommand => "unknown_command",
        OpError::OpFailed(_) => "op_failed",
        OpError::Deadline => "deadline",
        OpError::Unwritten => "unwritten",
        OpError::Channel => "channel",
        OpError::Inadmissible => "inadmissible",
    }
}

fn managed_params(request: ManagedRequest) -> Value {
    let mut pairs = Vec::new();
    if let Some(signed) = request.signed {
        let values = [signed.payload, signed.nonce, signed.mac];
        for (name, value) in SIGNED_HEADERS.into_iter().zip(values) {
            pairs.push((name.to_owned(), value));
        }
    }
    if let Some(bearer) = request.bearer {
        pairs.push(("authorization".to_owned(), format!("Bearer {bearer}")));
    }
    for (name, value) in &request.identity {
        pairs.push((name.as_str().to_owned(), latin1(value.as_bytes())));
    }
    json!({
        "method": request.method.as_str(),
        "raw_path": request.raw_path,
        "query_string": latin1(&request.raw_query),
        "body": STANDARD.encode(&request.body),
        "headers": json!(pairs).to_string(),
        "budget_ms": MANAGED_BUDGET_MS,
    })
}

/// The bytes as the text the op encodes back to the same bytes.
fn latin1(bytes: &[u8]) -> String {
    bytes.iter().copied().map(char::from).collect()
}

/// Only the op's exact admission admits, and only its exact refusal refuses.
fn managed_verdict(reply: Value) -> Result<ManagedVerdict, PortUnavailable> {
    if reply == json!({"admitted": true}) {
        return Ok(ManagedVerdict::Admitted);
    }
    let Value::Object(mut reply) = reply else {
        return Err(PortUnavailable);
    };
    let status = reply
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok())
        .and_then(|status| StatusCode::from_u16(status).ok())
        .filter(|status| status.is_client_error() || status.is_server_error());
    let body = reply.remove("body");
    match (reply.get("admitted"), status, body) {
        (Some(Value::Bool(false)), Some(status), Some(body @ Value::Object(_)))
            if reply.len() == 2 =>
        {
            Ok(ManagedVerdict::Refused { status, body })
        }
        _ => Err(PortUnavailable),
    }
}

/// The worker's active protected runs, read with the caller's credential.
pub struct WorkerProtectedRuns {
    worker: SocketAddr,
    home: PathBuf,
    client: Client<HttpConnector, Empty<Bytes>>,
}

impl WorkerProtectedRuns {
    /// Reads from the loopback `worker`. `home` holds gdaemon's own break-glass credential.
    pub fn new(worker: SocketAddr, home: PathBuf) -> Self {
        // No connection is kept, so a read never goes out on one to an earlier worker.
        let client = Client::builder(TokioExecutor::new())
            .pool_max_idle_per_host(0)
            .build_http();
        Self {
            worker,
            home,
            client,
        }
    }

    /// The caller's own credential. A signed or managed caller has none to forward, so gdaemon
    /// reads with its own break-glass credential.
    fn credential(&self, caller: &Caller) -> Option<HeaderMap> {
        let (name, value) = match caller {
            Caller::ApiKey(identity) => return Some(identity.clone()),
            Caller::Cookie(cookie) => (COOKIE, format!("gobby_session={cookie}")),
            Caller::BreakGlass(presented) => (BREAK_GLASS, presented.clone()),
            Caller::Signed | Caller::Managed => {
                let own = break_glass::credential(&break_glass::path(&self.home))?;
                (BREAK_GLASS, own)
            }
        };
        let mut value = HeaderValue::from_str(&value).ok()?;
        value.set_sensitive(true);
        Some(HeaderMap::from_iter([(name, value)]))
    }

    async fn read(&self, credential: HeaderMap) -> Option<Vec<Value>> {
        let uri = format!("http://{}/api/admin/cron/protected-runs", self.worker);
        let mut request = Request::get(uri).body(Empty::new()).ok()?;
        *request.headers_mut() = credential;
        let response = self.client.request(request).await.ok()?;
        if response.status() != StatusCode::OK {
            return None;
        }
        let body = Limited::new(response.into_body(), RUNS_LIMIT);
        let body = body.collect().await.ok()?.to_bytes();
        match serde_json::from_slice::<Value>(&body)
            .ok()?
            .get_mut("runs")?
            .take()
        {
            Value::Array(runs) => Some(runs),
            _ => None,
        }
    }
}

const BREAK_GLASS: HeaderName = HeaderName::from_static(break_glass::HEADER);

impl ProtectedRunsPort for WorkerProtectedRuns {
    fn protected_runs(
        &self,
        caller: &Caller,
    ) -> BoxFuture<'_, Result<Vec<Value>, PortUnavailable>> {
        let credential = self.credential(caller);
        Box::pin(async move {
            let read = self.read(credential.ok_or(PortUnavailable)?);
            match timeout(RUNS_WAIT, read).await {
                Ok(Some(runs)) => Ok(runs),
                _ => Err(PortUnavailable),
            }
        })
    }
}

/// Python's restart start proof, begun and polled through the worker.
pub struct WorkerStartProof<C = WorkerLink>(WorkerOps<C>);

impl<C: WorkerChannel + Send + 'static> WorkerStartProof<C> {
    pub fn new(ops: WorkerOps<C>) -> Self {
        Self(ops)
    }

    /// One begin or poll under its 1 s wait. A call that wrote no frame reached nothing on the
    /// worker, so it is made again at the next tick until `end`.
    /// `retries` counts the calls made again.
    async fn call(
        &self,
        action: &str,
        proof_id: &str,
        end: Instant,
        retries: &mut u32,
    ) -> Result<Value, OpError> {
        let params = json!({"action": action, "proof_id": proof_id});
        loop {
            let deadline = end.min(Instant::now() + PROOF_CALL);
            match self
                .0
                .invoke("restart_start_proof", params.clone(), deadline)
                .await
            {
                Err(OpError::Unwritten) if Instant::now() < end => {
                    *retries += 1;
                    sleep_until(end.min(Instant::now() + PROOF_POLL)).await;
                }
                answer => return answer,
            }
        }
    }

    /// Begins the proof and polls it to its answer: None passes. An error names the call.
    async fn prove(
        &self,
        retries: &mut u32,
    ) -> Result<Result<Option<String>, PortUnavailable>, (&'static str, OpError)> {
        let end = Instant::now() + PROOF_BOUND;
        let begun = self
            .call("begin", "", end, retries)
            .await
            .map_err(|e| ("begin", e))?;
        let Some(proof_id) = begun["proof_id"].as_str() else {
            return Ok(Err(proof_unreadable("begin")));
        };
        loop {
            sleep_until(end.min(Instant::now() + PROOF_POLL)).await;
            if Instant::now() >= end {
                return Err(("poll", OpError::Unwritten));
            }
            let reply = self
                .call("poll", proof_id, end, retries)
                .await
                .map_err(|e| ("poll", e))?;
            match (reply["done"].as_bool(), reply.get("refusal")) {
                (Some(false), _) => {}
                (Some(true), Some(Value::Null)) => return Ok(Ok(None)),
                (Some(true), Some(Value::String(refusal))) => {
                    return Ok(Ok(Some(refusal.clone())));
                }
                _ => return Ok(Err(proof_unreadable("poll"))),
            }
        }
    }
}

/// Warn that the start proof's `call` answered a reply the binding does not read, naming the
/// call only: never the reply.
fn proof_unreadable(call: &'static str) -> PortUnavailable {
    tracing::warn!(
        target: "gobby.daemon",
        call,
        error = MALFORMED_REPLY,
        "start proof reply unreadable"
    );
    PortUnavailable
}

impl<C: WorkerChannel + Send + 'static> StartProofPort for WorkerStartProof<C> {
    fn refusal(&self) -> BoxFuture<'_, Result<Option<String>, PortUnavailable>> {
        Box::pin(async {
            let started = Instant::now();
            let mut retries = 0;
            let answer = match self.prove(&mut retries).await {
                Ok(answer) => answer,
                Err((call, error)) => {
                    tracing::warn!(target: "gobby.daemon", call, ?error, "start proof call failed");
                    match error {
                        OpError::NotServing => Err(PortUnavailable),
                        OpError::OpFailed(message) => Ok(Some(message)),
                        OpError::UnknownCommand => Ok(Some(
                            "start proof is unavailable: unknown_command".to_owned(),
                        )),
                        // Unwritten escapes `call` only at the 62 s bound.
                        OpError::Unwritten => Ok(Some(PROOF_LATE.to_owned())),
                        OpError::Deadline => Ok(Some(PROOF_MISSED.to_owned())),
                        // The proof is an admitted call, so it is never Inadmissible.
                        OpError::Channel | OpError::Inadmissible => {
                            Ok(Some(PROOF_CLOSED.to_owned()))
                        }
                    }
                }
            };
            tracing::info!(
                target: "gobby.daemon",
                elapsed_ms = started.elapsed().as_millis() as u64,
                retries,
                passed = matches!(answer, Ok(None)),
                "start proof finished"
            );
            answer
        })
    }
}

/// DAEMON BACK, sent through the worker's mailbox.
pub struct WorkerNotices<C = WorkerLink>(WorkerOps<C>);

impl<C: WorkerChannel + Send + 'static> WorkerNotices<C> {
    pub fn new(ops: WorkerOps<C>) -> Self {
        Self(ops)
    }
}

impl<C: WorkerChannel + Send + 'static> NoticePort for WorkerNotices<C> {
    /// Sends BACK; a failure is logged and never raised. HOLD is Python's own in the worker form.
    fn send(&self, notice: Notice, deadline: Instant) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if notice == Notice::Hold {
                return;
            }
            let params =
                json!({"notice": "back", "timeout_seconds": NOTICE.as_secs_f64().to_string()});
            let deadline = deadline.min(Instant::now() + NOTICE);
            match self.0.invoke("restart_notice", params, deadline).await {
                Ok(reply) if reply["aborted"] == true => {
                    tracing::warn!(target: "gobby.lifecycle", "BACK notice aborted");
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(target: "gobby.lifecycle", ?error, "BACK notice failed");
                }
            }
        })
    }
}

#[cfg(all(test, unix))]
mod tests;
