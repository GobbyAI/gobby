//! Deferred session materialization for admitted deliveries
//! (`activate_deferred_session`, hooks/session_materialize.py). Dormant: nothing binds it into
//! a production composition until the joint switch.

use std::sync::Arc;
use std::time::Instant;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::adapters::help_routing::HelpRouting;
use gobby_ingress::pipeline::ordering::Webhooks;
use gobby_ingress::seams::{HandlerError, PendingContextError};
use gobby_ingress::sessions::activation::DeferredMaterialization;
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::StatusSink;
use gobby_workflows::engine::driver::RuleDriver;
use gobby_workflows::event::{ContextPart, HookEvent, HookResponse};
use serde_json::{Map, Value};
use uuid::Uuid;

/// The session-start activation body of a materialized session
/// (`activate_materialized_session`, event_handlers/_session_start/materialize.py:178).
pub trait MaterializedActivation: Send + Sync {
    /// Activate `session` for `event` and return the startup context it contributes.
    fn activate<'a>(
        &'a self,
        event: &'a mut HookEvent,
        session: &'a SessionRow,
        transcript_path: Option<&'a str>,
    ) -> BoxFut<'a, Result<Vec<ContextPart>, HandlerError>>;
}

/// The transcript path of a deferred session (`_derive_transcript_path`), recorded on its row
/// when it changed.
pub trait TranscriptRederive: Send + Sync {
    fn rederive<'a>(
        &'a self,
        event: &'a HookEvent,
        session: &'a SessionRow,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>>;
}

/// The agent instructions a non-prompt activation adds to the startup response
/// (`_inject_agent_instructions_if_needed`). A `Handler` error is logged and skipped.
pub trait AgentInstructions: Send + Sync {
    fn inject<'a>(
        &'a self,
        event: &'a HookEvent,
        session: &'a SessionRow,
        response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

/// The stashed startup claim a full-context activation commits
/// (`commit_stashed_startup_claim`).
pub trait StartupClaimCommit: Send + Sync {
    fn commit<'a>(
        &'a self,
        session: &'a SessionRow,
        metadata: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

/// A step with no owner bound: it refuses as unavailable.
pub struct UnboundStep;

fn unbound<T>(step: &str) -> Result<T, HandlerError> {
    Err(HandlerError::SeamUnavailable {
        message: step.to_owned(),
    })
}

impl MaterializedActivation for UnboundStep {
    fn activate<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        _session: &'a SessionRow,
        _transcript_path: Option<&'a str>,
    ) -> BoxFut<'a, Result<Vec<ContextPart>, HandlerError>> {
        Box::pin(async { unbound("materialized session activation") })
    }
}

impl TranscriptRederive for UnboundStep {
    fn rederive<'a>(
        &'a self,
        _event: &'a HookEvent,
        _session: &'a SessionRow,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>> {
        Box::pin(async { unbound("deferred transcript re-derive") })
    }
}

impl AgentInstructions for UnboundStep {
    fn inject<'a>(
        &'a self,
        _event: &'a HookEvent,
        _session: &'a SessionRow,
        _response: &'a mut HookResponse,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { unbound("agent instructions") })
    }
}

impl StartupClaimCommit for UnboundStep {
    fn commit<'a>(
        &'a self,
        _session: &'a SessionRow,
        _metadata: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async { unbound("startup claim commit") })
    }
}

/// The hub's deferred materialization: a deferred session's startup runs on its first
/// activity hook, on the session row the admitted delivery bound.
pub struct HubDeferredMaterialization {
    pub pool: Arc<Pool>,
    pub status: StatusSink,
    pub hub_machine: Uuid,
    pub rules: Arc<dyn RuleDriver>,
    pub webhooks: Arc<dyn Webhooks>,
    pub help: Arc<dyn HelpRouting + Send + Sync>,
    pub body: Arc<dyn MaterializedActivation>,
    pub transcript: Arc<dyn TranscriptRederive>,
    pub agent_instructions: Arc<dyn AgentInstructions>,
    pub startup_claim: Arc<dyn StartupClaimCommit>,
}

impl DeferredMaterialization for HubDeferredMaterialization {
    fn has_deferred_help_activation<'a>(&'a self, _event: &'a HookEvent) -> BoxFut<'a, bool> {
        Box::pin(async { false })
    }

    fn activate<'a>(
        &'a self,
        _event: &'a mut HookEvent,
        _deadline: Instant,
    ) -> BoxFut<'a, Result<Option<HookResponse>, HandlerError>> {
        Box::pin(async { unbound("deferred materialization service") })
    }

    fn report_activation_error(&self, _error: &HandlerError) {}

    fn report_flush_error(&self, _error: &PendingContextError) {}
}
