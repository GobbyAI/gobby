//! Exact managed-run identity gate, before deferred session mutations.

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::{HookEvent, HookEventType};
use serde_json::Value;
use uuid::Uuid;

use crate::{pipeline::DispatchError, sessions::lookup::BoundSession};

#[cfg(test)]
mod tests;

/// The expected run ID comes from the same durable row as the bound session.
#[derive(Clone, Copy)]
pub struct ManagedIdentity<'a> {
    pub session: &'a BoundSession,
    pub expected_run_id: &'a str,
}

/// The run owner projects the provisional resume phases into one typed state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ManagedRunState {
    Durable,
    Provisional { original_run_id: Option<String> },
}

/// Only an error classification, never the owner's raw error payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FinalizationFailure {
    pub error_class: &'static str,
}

/// The lifecycle owner performs the actual durable run lookup and finalization.
pub trait ManagedRunOwner: Send + Sync {
    fn read_run<'a>(
        &'a self,
        run_id: &'a str,
    ) -> BoxFut<'a, Result<Option<ManagedRunState>, DispatchError>>;
    fn finalize_resume<'a>(
        &'a self,
        original_run_id: &'a str,
        successor_run_id: &'a str,
        child_session_id: &'a str,
    ) -> BoxFut<'a, Result<(), FinalizationFailure>>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagedDisposition {
    ContinueUnmanaged,
    ContinueManaged,
    SkipAmbiguous,
    SkipStale,
}

/// The managed run verified for a particular SessionEnd delivery.
#[derive(Debug)]
pub struct AdmittedSessionEndRun {
    session_id: Uuid,
    run_id: Uuid,
}

impl AdmittedSessionEndRun {
    pub fn session_id(&self) -> Uuid {
        self.session_id
    }

    pub fn run_id(&self) -> Uuid {
        self.run_id
    }
}

/// Bind the exact run accepted by the managed ingress gate to the ended session.
pub async fn admit_session_end_run(
    event: &HookEvent,
    identity: Option<ManagedIdentity<'_>>,
    owner: &dyn ManagedRunOwner,
) -> Result<Option<AdmittedSessionEndRun>, DispatchError> {
    let Some(identity) = identity.filter(|_| event.event_type == HookEventType::SessionEnd) else {
        return Ok(None);
    };
    if managed_run_gate(event, Some(identity), owner).await? != ManagedDisposition::ContinueManaged
    {
        return Ok(None);
    }
    let session_id = Uuid::parse_str(&identity.session.row().id)
        .map_err(|_| retryable("managed terminal hook has an invalid bound session id"))?;
    let run_id = Uuid::parse_str(identity.expected_run_id)
        .map_err(|_| retryable("managed terminal hook has an invalid admitted run id"))?;
    Ok(Some(AdmittedSessionEndRun { session_id, run_id }))
}

/// Unknown or stale terminal deliveries acknowledge without lifecycle writes.
/// A matching provisional run must be finalized by its owner before continuing.
pub fn managed_run_gate<'a>(
    event: &'a HookEvent,
    identity: Option<ManagedIdentity<'a>>,
    owner: &'a dyn ManagedRunOwner,
) -> BoxFut<'a, Result<ManagedDisposition, DispatchError>> {
    Box::pin(async move {
        if !matches!(
            event.event_type,
            HookEventType::SessionEnd | HookEventType::Stop | HookEventType::AfterAgent
        ) {
            return Ok(ManagedDisposition::ContinueUnmanaged);
        }
        let Some(identity) = identity.filter(|identity| !identity.expected_run_id.is_empty())
        else {
            return Ok(ManagedDisposition::ContinueUnmanaged);
        };
        let Some(supplied) = event
            .data
            .get("terminal_context")
            .and_then(|context| context.get("gobby_agent_run_id"))
            .and_then(Value::as_str)
            .filter(|id| canonical_uuid(id))
        else {
            return Ok(ManagedDisposition::SkipAmbiguous);
        };
        if supplied != identity.expected_run_id {
            return Ok(ManagedDisposition::SkipStale);
        }
        let run = owner
            .read_run(identity.expected_run_id)
            .await?
            .ok_or_else(|| retryable("managed hook run is not durable yet"))?;
        if let ManagedRunState::Provisional { original_run_id } = run {
            let original = original_run_id
                .as_deref()
                .filter(|id| canonical_uuid(id))
                .ok_or_else(|| {
                    retryable("provisional resume is missing its original run identity")
                })?;
            owner
                .finalize_resume(
                    original,
                    identity.expected_run_id,
                    &identity.session.row().id,
                )
                .await
                .map_err(|error| {
                    retryable(format!(
                        "provisional resume finalization failed: {}",
                        error.error_class
                    ))
                })?;
        }
        Ok(ManagedDisposition::ContinueManaged)
    })
}

fn retryable(reason: impl Into<String>) -> DispatchError {
    DispatchError::ManagedRunRetryable {
        reason: reason.into(),
    }
}

// Python compares the canonical UUID spelling with the input lowercased;
// identity equality itself remains case-sensitive.
fn canonical_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}
