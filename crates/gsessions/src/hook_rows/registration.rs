use gobby_core::checkout_admission::Error as CheckoutError;

use crate::model::SessionRow;
use crate::register::{
    LIVE_STATUSES, MissingTranscript, RegisterError, Registration, RegistrationDetails,
    register_with_details, retry_disappeared,
};

use super::{
    DomainError, DomainErrorClass, HookExternalSession, HookMutationScope, HookRegistration,
    HookRows, PERSONAL_PROJECT_ID, RegistrationParent, Row, StatusEffects, Uuid,
    dispatch_after_commit,
};

impl HookRows<'_> {
    /// Register a hook session on this machine. A hook's `machine_id` is only a claim: one
    /// naming another machine is refused before anything is written, as Python's
    /// `require_local_machine_id` refuses it.
    pub async fn register_session(
        &self,
        hook: HookRegistration<'_>,
    ) -> Result<Option<Uuid>, DomainError> {
        self.register(hook, None).await
    }

    /// Refresh the exact terminal session previously admitted by detached replay.
    pub async fn register_bound_session(
        &self,
        hook: HookRegistration<'_>,
        (session, scope): (Uuid, HookMutationScope),
    ) -> Result<Option<Uuid>, DomainError> {
        self.register(
            HookRegistration {
                project_id: Some(scope.project_id),
                machine_id: Some(scope.machine_id),
                ..hook
            },
            Some(session),
        )
        .await
    }

    async fn register(
        &self,
        hook: HookRegistration<'_>,
        bound_session: Option<Uuid>,
    ) -> Result<Option<Uuid>, DomainError> {
        let machine_id = self.local_machine;
        if let Some(claimed) = hook.machine_id.filter(|claimed| *claimed != machine_id) {
            return Err(DomainError::new(
                DomainErrorClass::Conflict,
                format!(
                    "Session {} belongs to machine {claimed}, not current machine {machine_id}",
                    hook.external_id
                ),
            ));
        }
        let project_id = match hook.project_id {
            Some(project_id) => project_id,
            None => Uuid::parse_str(PERSONAL_PROJECT_ID).map_err(DomainError::internal)?,
        };
        let (parent_session_id, set_parent) = match hook.parent {
            RegistrationParent::Infer => (None, false),
            RegistrationParent::Explicit(parent) => (parent, true),
        };
        let registration = Registration {
            external_id: hook.external_id,
            source: hook.source,
            project_id,
            machine_id,
            transcript_path: hook.transcript_path,
            git_branch: hook.git_branch,
            parent_session_id,
            agent_run_id: None,
            agent_depth: hook.agent_depth,
            sandbox_enabled: hook.sandbox_enabled,
            sandbox_policy_hash: None,
        };
        let details = RegistrationDetails {
            bound_session,
            reuse_any_project: hook.project_id.is_none(),
            set_parent,
            terminal_context: hook.terminal_context.filter(|context| !context.is_empty()),
            workflow_name: hook.workflow_name,
            workspace_path: hook.project_path,
            refused_workspace: None,
            run: self.run.run(),
        };
        let mut result = self.register_attempt(&registration, &details).await;
        if bound_session.is_none()
            && matches!(
                &result,
                Err(RegisterError::Checkout(
                    CheckoutError::Busy | CheckoutError::Stale
                ))
            )
        {
            // Continue live hook processing after the refused transaction rolls back.
            let detached = RegistrationDetails {
                workspace_path: None,
                refused_workspace: details.workspace_path,
                ..details
            };
            result = self.register_attempt(&registration, &detached).await;
        }
        let row = match result {
            Ok(row) => row,
            Err(RegisterError::BindingChanged) => return Ok(None),
            Err(error @ RegisterError::RunRefused) => {
                self.run.refuse();
                return Err(error.into());
            }
            Err(error) if bound_session.is_some() => return Err(error.into()),
            Err(error @ RegisterError::MachineOwnership { .. }) => return Err(error.into()),
            Err(error) => {
                tracing::warn!(target: "gobby.sessions", %error, "hook session registration failed");
                let query = HookExternalSession {
                    external_id: hook.external_id,
                    source: hook.source,
                    project_id: hook.project_id,
                    session_type: Some("terminal"),
                };
                match self.recover_registration(query).await {
                    // Python's recovery skips the owner check its `register` makes; the
                    // native path keeps it (accepted difference, found:SES-2 in record.md).
                    Ok(Some(row)) if row.machine_id != machine_id => {
                        return Err(RegisterError::MachineOwnership {
                            session_id: row.id,
                            owner: row.machine_id,
                            current: machine_id,
                        }
                        .into());
                    }
                    Ok(Some(row)) => row,
                    Err(error) if error.class() == DomainErrorClass::Conflict => return Err(error),
                    Ok(None) => return Ok(None),
                    Err(error) => {
                        tracing::debug!(target: "gobby.sessions", %error, "hook registration recovery failed");
                        return Ok(None);
                    }
                }
            }
        };
        self.cache_row(&row, &row.source);
        Ok(Some(row.id))
    }

    async fn register_attempt(
        &self,
        registration: &Registration<'_>,
        details: &RegistrationDetails<'_>,
    ) -> Result<SessionRow, RegisterError> {
        retry_disappeared(|| async {
            self.pool
                .transaction(None, async |tx| -> Result<_, RegisterError> {
                    let registered =
                        register_with_details(tx, registration, MissingTranscript::Clear, details)
                            .await?;
                    // A detached replay locks its row ahead of the variables and runs no start.
                    if details.bound_session.is_none() {
                        self.mark_start(tx, registered.row.id).await?;
                    }
                    dispatch_after_commit(
                        tx,
                        self.status.clone(),
                        StatusEffects {
                            session_id: registered.row.id,
                            project_id: registered.row.project_id,
                            event: registered.event,
                            transition: None,
                        },
                    );
                    Ok(registered.row)
                })
                .await
        })
        .await
    }

    async fn recover_registration(&self, query: HookExternalSession<'_>) -> Row {
        if let Some(row) = self.find_by_external_id(query).await? {
            return Ok(Some(row));
        }
        let mut rows = self
            .query_rows(
                "WHERE s.external_id = $1 AND s.source = $2 AND s.session_type = 'terminal'
                   AND s.status = ANY($3) ORDER BY s.updated_at DESC LIMIT 1",
                &[&query.external_id, &query.source, &&LIVE_STATUSES[..]],
            )
            .await?;
        Ok(rows.pop().filter(|row| {
            query
                .project_id
                .is_none_or(|project| row.project_id == project)
        }))
    }
}
