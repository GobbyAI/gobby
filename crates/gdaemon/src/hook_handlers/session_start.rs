use gobby_ingress::seams::HandlerError;
use gobby_ingress::sessions::verified_identity::VerifiedSession;
use gobby_sessions::hook_rows::{HookMutationScope, HookRegistration};
use gobby_workflows::event::{HookDecision, HookEvent, HookResponse};
use serde_json::Value;
use uuid::Uuid;

use admission::native::NativeStartAdmission;
use admission::{StartDisposition, StartMode, admit_session_start_verified};
use materialize::native::{
    NativeStartInputs, NativeStartRows, StartTerminalEffects, materialize_with_binding,
};
use materialize::{LifecycleScope, VerifiedResume};
use response::native::NativeSessionStartResponse;

pub mod admission;
pub mod materialize;
pub mod response;
pub mod terminal_owner;

/// Owners and proof for one admitted SessionStart delivery.
pub struct NativeSessionStart<'a> {
    pub admission: &'a NativeStartAdmission<'a>,
    pub rows: &'a NativeStartRows<'a>,
    pub terminal: Option<&'a dyn StartTerminalEffects>,
    pub response: &'a NativeSessionStartResponse<'a>,
    pub verified_resume: Option<&'a VerifiedSession>,
}

impl NativeSessionStart<'_> {
    pub async fn handle(
        &self,
        event: &mut HookEvent,
        inputs: NativeStartInputs<'_>,
    ) -> Result<HookResponse, HandlerError> {
        self.handle_with_binding(event, inputs, None).await
    }

    pub(crate) async fn handle_with_binding(
        &self,
        event: &mut HookEvent,
        inputs: NativeStartInputs<'_>,
        binding: Option<(Uuid, HookMutationScope)>,
    ) -> Result<HookResponse, HandlerError> {
        let (admitted, verified_compact) =
            admit_session_start_verified(event, self.admission).await?;
        let precreated = match &admitted {
            StartDisposition::Skip | StartDisposition::Defer => return Ok(HookResponse::default()),
            StartDisposition::Refuse(reason) => {
                return Ok(HookResponse {
                    decision: HookDecision::Block,
                    reason: Some(reason.clone()),
                    ..HookResponse::default()
                });
            }
            StartDisposition::PreCreated(row) => Some(row),
            StartDisposition::Materialize { .. } => None,
        };
        // Admission has resolved and replaced the event project for materialization.
        let project = self
            .admission
            .resolved_project
            .or_else(|| event.project_id.as_deref()?.parse::<Uuid>().ok())
            .or_else(|| precreated.map(|row| row.project_id))
            .ok_or_else(|| HandlerError::Ingress {
                reason: "SessionStart has no admitted project".into(),
            })?;
        let machine = self.admission.hub_machine;
        let verified_resume = match &admitted {
            StartDisposition::Materialize {
                mode: StartMode::Resume,
                row: Some(row),
                ..
            } => self.verified_resume.filter(|proof| {
                proof.session_id() == row.id
                    && proof.hub_machine() == machine
                    && proof.project_id() == row.project_id
                    && proof.source() == event.source
                    && proof.external_id() == row.external_id
                    && row.external_id == event.session_id.trim()
            }),
            _ => None,
        };
        let scope = LifecycleScope {
            machine,
            project,
            verified_precreated: precreated.map(|row| row.id),
            verified_resume: verified_resume.and_then(|proof| {
                Some(VerifiedResume {
                    session_id: proof.session_id(),
                    owner: proof.resume_owner()?,
                })
            }),
            verified_compact,
        };
        let terminal_context = event
            .data
            .get("terminal_context")
            .and_then(Value::as_object)
            .cloned();
        let inputs = NativeStartInputs {
            registration: HookRegistration {
                terminal_context: terminal_context.as_ref(),
                ..inputs.registration
            },
            ..inputs
        };
        let materialized = materialize_with_binding(
            event,
            &scope,
            admitted,
            self.rows,
            inputs,
            self.terminal,
            binding,
        )
        .await?;
        response::handle_session_start(event, &scope, materialized, self.response).await
    }
}
