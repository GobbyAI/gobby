//! Renewal of a maintenance execution's principal (O59; rulings R27 and R35.3). Python's handshake
//! always tries a first issuance here and refuses, so these rules are ruled behavior.
//!
//! One unrevoked, unexpired binding that matches the request rotates. While a predecessor drains,
//! its matching successor is reused. Anything else refuses and writes nothing: first issuance
//! stays with the launch path. A rotation is confirmed against the binding states before the
//! successor is used, and a failed check takes the rotation's own compensation. Nothing is
//! retried.

use std::sync::Arc;
use std::time::SystemTime;

use uuid::Uuid;

use super::bootstrap::require_private_files;
use super::credential::{
    Failure, ManagedCredential, ManagedCredentials, auth_schema, validate_expiry,
};
use super::retry::{OwnedGrantSigning, detached};
use super::rotation::{BindingState, NoProbe, Owner, RotationContext, RotationError};

/// `principal_bindings.owner_kind` of a maintenance execution.
pub(super) const MAINTENANCE: &str = "maintenance";

const NO_MATCH: &str = "maintenance execution has no matching live binding";

/// The authority a maintenance capability's verified claims name.
#[derive(Debug, Clone, Copy)]
pub struct MaintenanceRenewal {
    pub managed_execution_id: Uuid,
    pub project_id: Uuid,
    pub machine_id: Uuid,
}

impl MaintenanceRenewal {
    /// `issue_maintenance_principal` writes the execution as the session and no agent run.
    fn matches(&self, binding: &BindingState) -> bool {
        binding.owner_kind == MAINTENANCE
            && binding.agent_run_id.is_none()
            && binding.session_id == Some(self.managed_execution_id)
            && binding.project_id == Some(self.project_id)
            && binding.issuing_machine_id == Some(self.machine_id)
    }
}

/// Rotates or reuses the execution's principal, once, and answers it with the code overlay its
/// binding carries. A caller that is dropped never cancels a rotation half way through.
pub async fn renew_maintenance(
    credentials: Arc<ManagedCredentials>,
    request: MaintenanceRenewal,
    expires_at: SystemTime,
    signing: OwnedGrantSigning,
) -> Result<(ManagedCredential, Option<Uuid>), RotationError> {
    require_private_files()?;
    detached(async move {
        let context = RotationContext {
            signing: Some(signing.borrowed()),
            probe: &NoProbe,
        };
        credentials.renew(&request, expires_at, &context).await
    })
    .await
}

impl ManagedCredentials {
    async fn renew(
        &self,
        request: &MaintenanceRenewal,
        expires_at: SystemTime,
        context: &RotationContext<'_>,
    ) -> Result<(ManagedCredential, Option<Uuid>), RotationError> {
        let execution = request.managed_execution_id;
        let issued_at = SystemTime::now();
        let expires_at = validate_expiry(issued_at, expires_at)?;
        let bindings = self.binding_states(execution).await?;
        if !bindings.iter().all(|binding| request.matches(binding)) {
            return Err(RotationError::Authorization(NO_MATCH));
        }
        match bindings.as_slice() {
            // The rotation SQL accepts an expired binding, so the expiry is checked here.
            [live]
                if live.is_current()
                    && live.login_capable == Some(true)
                    && live.expires_at.is_some_and(|expiry| expiry > issued_at) =>
            {
                self.heartbeat().await?;
                let rotated = self
                    .rotate_generation(
                        execution,
                        live.credential_generation,
                        (issued_at, expires_at),
                        Some(live),
                        context,
                    )
                    .await?
                    .ok_or(RotationError::LostRace)?;
                Ok((rotated, live.code_overlay_project_id))
            }
            [first, _] => {
                let owner = Owner {
                    kind: MAINTENANCE,
                    agent_run_id: None,
                    session_id: execution,
                    project_id: request.project_id,
                };
                let reused = self
                    .reuse_owned_during_drain(execution, &owner, context.probe)
                    .await?
                    .ok_or(RotationError::Authorization(NO_MATCH))?;
                // Reuse requires both bindings to carry the same overlay.
                Ok((reused, first.code_overlay_project_id))
            }
            _ => Err(RotationError::Authorization(NO_MATCH)),
        }
    }

    /// R35.3's check after the rotation SQL returned `successor`, which checks neither under its
    /// lock: the execution can still log in, and the binding `matched` before the rotation is
    /// unrevoked, unchanged and draining into the current successor.
    ///
    /// The successor's own role makes the execution login-capable, so the predecessor's role is
    /// checked too.
    pub(super) async fn maintenance_rotation_holds(
        &self,
        matched: &BindingState,
        successor: i32,
    ) -> Result<bool, Failure> {
        let execution = matched.managed_execution_id;
        let login_capable: Option<bool> = {
            let client = self.pool.get().await?;
            let auth = auth_schema(&client).await?;
            client
                .query_one(
                    &format!("SELECT {auth}.managed_execution_is_login_capable($1)"),
                    &[&execution],
                )
                .await?
                .try_get(0)?
        };
        let bindings = self
            .binding_states(execution)
            .await
            .map_err(|_| Failure::Issuance)?;
        let generation = |wanted: i32| {
            bindings
                .iter()
                .find(|binding| binding.credential_generation == wanted)
        };
        let (Some(predecessor), Some(current)) = (
            generation(matched.credential_generation),
            generation(successor),
        ) else {
            return Ok(false);
        };
        Ok(login_capable == Some(true)
            && bindings.len() == 2
            && current.is_current()
            && predecessor.login_capable == Some(true)
            && predecessor.same_authority(matched)
            && predecessor.drains_into(current))
    }
}
