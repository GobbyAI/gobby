use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::session_variables::{SessionVariableError, SessionVariableMutation, mutate_in};
use serde_json::Value;
use tokio_postgres::Row;
use uuid::Uuid;

const LOCAL_ROUTE: &str = "_local_context_route";
const LOCAL_OBSERVATION: &str = "_local_context_observation";
pub(super) const UNAVAILABLE: &str = "Chat target is unavailable";

#[derive(Clone, Copy)]
pub(super) struct ChatOwner {
    pub session: Uuid,
    pub project: Uuid,
    pub machine: Uuid,
}

impl ChatOwner {
    pub(super) fn from_turn(target: &TurnIdentity, machine: Uuid) -> Option<Self> {
        let session = target.session_id.parse::<Uuid>().ok()?;
        let conversation = target.conversation_id.parse::<Uuid>().ok()?;
        (conversation == session).then_some(Self {
            session,
            project: target.project_id.parse().ok()?,
            machine,
        })
    }

    /// Matches the variable-then-row order of chat_rows::approve and chat_rows::clear.
    pub(super) async fn lock(self, tx: &Transaction<'_>) -> Result<Option<Row>, TransactionError> {
        tx.acquire_lock(&SessionVariableMutation {
            session_id: self.session,
        })
        .await?;
        tx.query_opt(
            "SELECT source, status FROM sessions WHERE id = $1 AND project_id = $2
                AND machine_id = $3 AND session_type = 'web_chat' FOR NO KEY UPDATE",
            &[&self.session, &self.project, &self.machine],
        )
        .await
    }
}

pub(super) async fn settle(
    pool: &Pool,
    owner: ChatOwner,
    provider: &str,
    context: Option<(Value, Value)>,
) -> Result<(), String> {
    let lease = pool.capture_fence();
    if !lease.is_armed_for(pool) {
        return Err(UNAVAILABLE.into());
    }
    let change = pool.fenced_transaction(None, async |tx| {
        let Some(row) = owner.lock(tx).await? else {
            return Ok::<_, SessionVariableError>(false);
        };
        if row.get::<_, &str>("source") != provider
            || matches!(row.get::<_, Option<&str>>("status"), None | Some("deleted"))
        {
            return Ok(false);
        }
        mutate_in(
            tx,
            owner.session,
            &[LOCAL_ROUTE, LOCAL_OBSERVATION],
            false,
            |variables| {
                if let Some((route, observation)) = context {
                    variables.insert(LOCAL_ROUTE.into(), route);
                    variables.insert(LOCAL_OBSERVATION.into(), observation);
                    ((), true)
                } else {
                    let route = variables.remove(LOCAL_ROUTE);
                    let observation = variables.remove(LOCAL_OBSERVATION);
                    ((), route.is_some() || observation.is_some())
                }
            },
        )
        .await?;
        Ok(true)
    });
    match lease.scope(change).await {
        Ok(true) => Ok(()),
        Ok(false) | Err(_) => Err(UNAVAILABLE.into()),
    }
}
