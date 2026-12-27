use gobby_agents::runs::store::HubRuns;
use gobby_agents::runs::{AgentRunRow, RunReadError, RunRowRead};
use gobby_core::mcp::{ToolCaller, ToolContext};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

pub(super) enum Lookup {
    Missing,
    Found(Uuid),
    Ambiguous(Vec<Uuid>),
}

pub(super) struct WaitCaller {
    pub session_id: Uuid,
    pub project_id: Uuid,
    user_id: Uuid,
}

impl WaitCaller {
    pub(super) fn verified(context: &ToolContext) -> Option<Self> {
        let (session, project, user) = match context.caller.as_ref()? {
            ToolCaller::Session {
                session_id,
                project_id,
                user_id,
            }
            | ToolCaller::Agent {
                session_id,
                project_id,
                user_id,
                ..
            } => (session_id, project_id, user_id.as_deref()?),
            _ => return None,
        };
        let session_id = Uuid::parse_str(session).ok()?;
        let project_id = Uuid::parse_str(project).ok()?;
        let user_id = Uuid::parse_str(user).ok()?;
        if Uuid::parse_str(context.session_id.as_deref()?).ok()? != session_id {
            return None;
        }
        Some(Self {
            session_id,
            project_id,
            user_id,
        })
    }

    pub(super) async fn lookup(
        &self,
        tx: &Transaction<'_>,
        reference: &str,
    ) -> Result<Lookup, TransactionError> {
        let reference = reference.trim();
        let exact = Uuid::parse_str(reference).ok();
        let prefix = if exact.is_none()
            && (8..32).contains(&reference.len())
            && reference.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            Some(reference.to_ascii_lowercase())
        } else {
            None
        };
        if exact.is_none() && prefix.is_none() {
            return Ok(Lookup::Missing);
        }
        let candidates = self.ids(tx, exact, prefix.as_deref(), false).await?;
        Ok(match candidates.as_slice() {
            [] => Lookup::Missing,
            [id] => Lookup::Found(*id),
            _ => Lookup::Ambiguous(candidates),
        })
    }

    pub(super) async fn run(
        &self,
        tx: &Transaction<'_>,
        id: Uuid,
        for_subscription: bool,
    ) -> Result<Option<AgentRunRow>, RunReadError> {
        if self
            .ids(tx, Some(id), None, for_subscription)
            .await?
            .is_empty()
        {
            return Ok(None);
        }
        HubRuns.run_row(tx, id).await
    }

    async fn ids(
        &self,
        tx: &Transaction<'_>,
        exact: Option<Uuid>,
        prefix: Option<&str>,
        for_subscription: bool,
    ) -> Result<Vec<Uuid>, TransactionError> {
        // Visibility precedes the limit and ambiguity check. Hold the run and its
        // authority rows through a subscription write. Completion and restart may
        // transition the run either before that lock or after the subscription commits.
        let lock = if for_subscription {
            "FOR UPDATE OF run FOR SHARE OF parent, host, caller, caller_host"
        } else {
            ""
        };
        let sql = format!(
            "SELECT run.id FROM agent_runs run
             JOIN sessions parent ON parent.id = run.parent_session_id
             JOIN machines host ON host.id = run.machine_id
             JOIN sessions caller ON caller.id = $5 AND caller.project_id = $3
             JOIN machines caller_host ON caller_host.id = caller.machine_id
             WHERE parent.project_id = $3 AND host.owner_user_id = $4
               AND caller_host.owner_user_id = $4
               AND (run.id = $1 OR starts_with(replace(run.id::text, '-', ''), $2))
             ORDER BY run.id LIMIT 2 {lock}"
        );
        let rows = tx
            .query(
                &sql,
                &[
                    &exact,
                    &prefix,
                    &self.project_id,
                    &self.user_id,
                    &self.session_id,
                ],
            )
            .await?;
        rows.into_iter()
            .map(|row| row.try_get(0).map_err(TransactionError::from))
            .collect()
    }
}
