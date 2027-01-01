//! One inbox envelope run without a request: the claim, admission and settlement of a live hook,
//! with nobody there to answer for it.
//!
//! Each replay runs in its own copy of the write-fence capture in force, with a refusal flag of
//! its own, so one refused envelope leaves the rest of a pass untouched. The binding that
//! activates the inbox drain must run each replay inside a capture of the serve pool; with none
//! in force a refusal is not seen and the replay settles as before.

use std::time::Duration;

use gobby_core::hook_ledger::{EpochScope, HookMachineMismatch, Ledger};
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::route_family::BoxFut;
use serde_json::Value;
use tokio::time::Instant;
use uuid::Uuid;

use super::{AdmissionHandle, Door, LOG, Lease, RESPONSE_CAPABILITY, Taken, claim_detached};
use crate::adapter_execution::{AdapterExecutionError, AdapterOutcome, AdmittedDelivery};
use crate::adapters::capabilities::logged_event_type;
use crate::envelope::Envelope;
use crate::hook_responses as answer;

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

/// Logs a replay cut at its time limit.
fn log_cut(
    stage: &str,
    source: &str,
    hook_type: &str,
    waited: Duration,
    elapsed: Duration,
    cutoff: Option<super::AdmissionCutoff>,
) {
    let event_type = logged_event_type(source, hook_type);
    let waited_ms = waited.as_millis();
    let elapsed_ms = elapsed.as_millis();
    let (holder_operation, holder_held_ms) = cutoff
        .and_then(|cutoff| cutoff.holder_operation_and_age())
        .unzip();
    tracing::warn!(target: LOG, stage, event_type, waited_ms, elapsed_ms, holder_operation, holder_held_ms, "replayed hook cut at its time limit");
}

impl Door {
    /// Runs one inbox envelope through the claim, admission and settlement of a live hook.
    /// `run` executes the delivery built for it, which carries no agent, peer or key
    /// and is marked as replayed.
    pub async fn replay<F>(&self, replay: Replay<'_>, execute: F) -> ReplayOutcome
    where
        F: FnOnce(
                AdmittedDelivery,
            ) -> BoxFut<'static, Result<AdapterOutcome, AdapterExecutionError>>
            + Send,
    {
        let Replay {
            ledger,
            envelope_id,
            envelope,
            hub,
            session,
            timeout,
        } = replay;
        // The drain quarantines both before it dispatches; here neither runs.
        let Ok(envelope) = Envelope::parse(envelope) else {
            return ReplayOutcome::Failed;
        };
        if envelope.response_capability != RESPONSE_CAPABILITY {
            return ReplayOutcome::Failed;
        }
        let machine = envelope.input_data["machine_id"]
            .as_str()
            .and_then(|id| Uuid::try_parse(id).ok());
        if machine != Some(hub) {
            return ReplayOutcome::MachineMismatch;
        }
        let scope = EpochScope::Local;
        let hook_type = envelope.hook_type.clone();
        let source = envelope.source.clone();
        let critical = envelope.critical;
        let mut pending = match claim_detached(ledger, envelope_id, scope).await {
            Ok(Taken::Owned(mut pending)) => {
                pending.hook_type.clone_from(&hook_type);
                pending
            }
            Ok(Taken::Answered(_)) => return ReplayOutcome::Settled,
            Ok(Taken::Duplicate { .. }) => return ReplayOutcome::Duplicate,
            Err(error) => {
                tracing::warn!(target: LOG, "replayed hook envelope claim failed: {error}");
                return ReplayOutcome::Failed;
            }
        };
        pending.fence = FenceCapture::current().map(|capture| capture.with_own_flag());
        let renewal = pending.lease.as_ref().map(Lease::renewal);
        let session = session.map(|id| id.to_string());
        let started = Instant::now();
        let deadline = started + timeout;
        let slot = match &session {
            None => None,
            Some(session) => match self
                .admission
                .acquire_for(session, timeout, deadline, "owed_replay")
                .await
            {
                Ok(slot) => Some(slot),
                Err(cutoff) => {
                    let waited = started.elapsed();
                    log_cut(
                        "session_admission",
                        &source,
                        &hook_type,
                        waited,
                        waited,
                        Some(cutoff),
                    );
                    pending.release().await;
                    return ReplayOutcome::AdapterTimeout;
                }
            },
        };
        let waited = started.elapsed();
        if !pending.owned().await {
            pending.disarm();
            return ReplayOutcome::Duplicate;
        }
        let execution = execute(AdmittedDelivery {
            envelope,
            admitted_header: Some(envelope_id.to_owned()),
            live_decision_id: None,
            platform_session_id: session,
            verified_agent: None,
            key_machine: None,
            agent_run: false,
            replayed: true,
            interaction_authority: None,
            peer: None,
            scope,
            hub: Some(hub),
            deadline: deadline.into_std(),
            admission: Box::new(AdmissionHandle::of(slot.as_ref())),
        });
        // A drain pass owns its callback. Unlike live delivery, cancellation cannot hand its
        // execution to a late finalizer after the drain has stopped.
        let work = async move {
            let (_slot, _renewal) = (slot, renewal);
            execution.await
        };
        let fenced = async {
            match pending.fence.clone() {
                Some(fence) => fence.scope(work).await,
                None => work.await,
            }
        };
        let result = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => None,
            result = fenced => (Instant::now() < deadline).then_some(result),
        };
        let Some(result) = result else {
            log_cut(
                "execution",
                &source,
                &hook_type,
                waited,
                started.elapsed(),
                None,
            );
            pending.release().await;
            return ReplayOutcome::AdapterTimeout;
        };
        // Ended authority keeps the file for a pass under the next lifetime.
        if pending.ended().await.is_some() {
            return ReplayOutcome::Failed;
        }
        let response = match result {
            // A minted credential has no caller to go to, so it ends here.
            Ok(outcome) if outcome.hold.is_some() && !answer::encodes_denial(&outcome.response) => {
                answer::block(&source, &hook_type, REPLAYED_HOLD_REASON)
            }
            Ok(outcome) => outcome.response,
            Err(
                AdapterExecutionError::InvalidRequest { message }
                | AdapterExecutionError::Failed { message },
            ) => {
                tracing::warn!(target: LOG, "replayed hook execution failed: {message}");
                answer::exception(&source, &hook_type, critical, &message)
            }
            Err(error) => {
                tracing::warn!(target: LOG, "replayed hook left for the next pass: {error}");
                pending.release().await;
                return match error {
                    AdapterExecutionError::EvaluationTimedOut { .. } => {
                        ReplayOutcome::AdapterTimeout
                    }
                    AdapterExecutionError::Forbidden { code }
                        if code == HookMachineMismatch::CODE =>
                    {
                        ReplayOutcome::MachineMismatch
                    }
                    _ => ReplayOutcome::Failed,
                };
            }
        };
        if pending.finalize(&Value::Object(response)).await {
            ReplayOutcome::Settled
        } else {
            ReplayOutcome::Failed
        }
    }
}
