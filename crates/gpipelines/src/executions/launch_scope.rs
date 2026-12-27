use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::mcp::{LauncherScope, UnboundOrigin};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CreateExecution, ExecutionStore, TxnError};

pub(crate) const CODE: &str = "launch_scope_unavailable";
pub(crate) const MESSAGE: &str = "The pipeline's original launch scope is unavailable";

fn unavailable() -> TxnError {
    TxnError(
        DomainError::new(DomainErrorClass::Conflict, MESSAGE).with_detail(json!({"code": CODE})),
    )
}

pub(crate) fn is_unavailable(error: &DomainError) -> bool {
    error.class() == DomainErrorClass::Conflict
        && error
            .detail()
            .and_then(|detail| detail.get("code"))
            .and_then(Value::as_str)
            == Some(CODE)
}

pub(super) async fn for_insert(
    tx: &Transaction<'_>,
    input: &CreateExecution,
    project: Uuid,
    machine: Uuid,
    launcher: &LauncherScope,
) -> Result<Value, TxnError> {
    if let Some(parent) = input.parent_execution_id {
        return Ok(read_verified(tx, parent, project, machine, true)
            .await?
            .encode());
    }
    let record = LaunchRecord::new(project, machine, input.session_id, launcher)
        .map_err(|_| unavailable())?;
    if !record.verify_in(tx, project, machine).await? {
        return Err(unavailable());
    }
    Ok(record.encode())
}

pub(super) async fn read_verified(
    tx: &Transaction<'_>,
    id: Uuid,
    project: Uuid,
    machine: Uuid,
    continuation: bool,
) -> Result<LaunchRecord, TxnError> {
    let row = tx.query_opt(
        "SELECT launch_scope FROM pipeline_executions WHERE id = $1 AND project_id = $2 FOR SHARE",
        &[&id, &project],
    ).await?.ok_or_else(unavailable)?;
    let value: Option<Value> = super::column(&row, "launch_scope").map_err(TxnError)?;
    let record = value
        .as_ref()
        .and_then(|value| LaunchRecord::decode(value).ok())
        .ok_or_else(unavailable)?;
    if (continuation && !record.permits_continuation())
        || !record.verify_in(tx, project, machine).await?
    {
        return Err(unavailable());
    }
    Ok(record)
}

impl ExecutionStore {
    /// Resolve the stored launcher for a verified running pipeline step on this machine.
    pub async fn verified_launcher(
        &self,
        execution: Uuid,
        project: Uuid,
        machine: Uuid,
    ) -> Result<LauncherScope, DomainError> {
        self.pool
            .transaction(None, async |tx| {
                self.check_run_lease().map_err(TxnError)?;
                let record = read_verified(tx, execution, project, machine, false).await?;
                self.check_run_lease().map_err(TxnError)?;
                Ok::<_, TxnError>(record.launcher())
            })
            .await
            .map_err(|error: TxnError| error.0)
    }

    pub(crate) async fn stored_launcher(
        &self,
        execution: Uuid,
        project: Uuid,
    ) -> Result<Option<LauncherScope>, DomainError> {
        match self.machine_id {
            Some(machine) => self
                .verified_launcher(execution, project, machine)
                .await
                .map(Some),
            None => Ok(None),
        }
    }
}

/// The original verified context of a pipeline launch. The approver or later caller
/// cannot supply these values. The record has no credential or verified run fact.
pub(crate) struct LaunchRecord {
    pub(crate) project_id: Uuid,
    pub(crate) machine_id: Uuid,
    pub(crate) session_id: Option<Uuid>,
    launcher: StoredLauncher,
}

#[derive(Clone, Copy)]
enum StoredLauncher {
    Bound(Option<Uuid>),
    Unbound(UnboundOrigin),
}

pub(crate) struct ScopeUnavailable;

impl LaunchRecord {
    pub(crate) fn new(
        project_id: Uuid,
        machine_id: Uuid,
        session_id: Option<Uuid>,
        launcher: &LauncherScope,
    ) -> Result<Self, ScopeUnavailable> {
        let launcher = match launcher {
            LauncherScope::Bound { user_id, .. } => {
                let user = user_id.as_deref().map(Uuid::parse_str).transpose();
                StoredLauncher::Bound(user.map_err(|_| ScopeUnavailable)?)
            }
            LauncherScope::Unbound { origin, .. } => StoredLauncher::Unbound(*origin),
        };
        Ok(Self {
            project_id,
            machine_id,
            session_id,
            launcher,
        })
    }

    pub(crate) fn decode(value: &Value) -> Result<Self, ScopeUnavailable> {
        let object = value.as_object().ok_or(ScopeUnavailable)?;
        let launcher = match object.get("kind").and_then(Value::as_str) {
            Some("bound") if object.len() == 5 => {
                StoredLauncher::Bound(nullable_id(object.get("user_id"))?)
            }
            Some(kind) if object.len() == 4 => StoredLauncher::Unbound(match kind {
                "no_request" => UnboundOrigin::NoRequest,
                "internal" => UnboundOrigin::Internal,
                "break_glass" => UnboundOrigin::BreakGlass,
                _ => return Err(ScopeUnavailable),
            }),
            _ => return Err(ScopeUnavailable),
        };
        Ok(Self {
            project_id: required_id(object.get("project_id"))?,
            machine_id: required_id(object.get("machine_id"))?,
            session_id: nullable_id(object.get("session_id"))?,
            launcher,
        })
    }

    pub(crate) fn encode(&self) -> Value {
        let mut value = json!({
            "project_id": self.project_id,
            "machine_id": self.machine_id,
            "session_id": self.session_id,
        });
        let kind = match self.launcher {
            StoredLauncher::Bound(user_id) => {
                value["user_id"] = json!(user_id);
                "bound"
            }
            StoredLauncher::Unbound(UnboundOrigin::NoRequest) => "no_request",
            StoredLauncher::Unbound(UnboundOrigin::Internal) => "internal",
            StoredLauncher::Unbound(UnboundOrigin::BreakGlass) => "break_glass",
        };
        value["kind"] = kind.into();
        value
    }

    fn user_id(&self) -> Option<Uuid> {
        match self.launcher {
            StoredLauncher::Bound(user_id) => user_id,
            StoredLauncher::Unbound(_) => None,
        }
    }

    pub(crate) fn permits_continuation(&self) -> bool {
        !matches!(
            self.launcher,
            StoredLauncher::Unbound(UnboundOrigin::BreakGlass)
        )
    }

    pub(crate) fn launcher(&self) -> LauncherScope {
        match self.launcher {
            StoredLauncher::Bound(user_id) => {
                LauncherScope::bound(user_id.map(|user_id| user_id.to_string()))
            }
            StoredLauncher::Unbound(origin) => LauncherScope::unbound_from(origin),
        }
    }

    /// Verify scope in the transaction that will use it. An ended session still supplies
    /// its stored identity, but conveys no live admission or principal to the caller.
    pub(crate) async fn verify_in(
        &self,
        tx: &Transaction<'_>,
        project_id: Uuid,
        machine_id: Uuid,
    ) -> Result<bool, TransactionError> {
        if self.project_id != project_id || self.machine_id != machine_id {
            return Ok(false);
        }
        if let Some(session) = self.session_id
            && tx
                .query_opt(
                    "SELECT id FROM sessions
                     WHERE id = $1 AND project_id = $2 AND machine_id = $3 FOR SHARE",
                    &[&session, &project_id, &machine_id],
                )
                .await?
                .is_none()
        {
            return Ok(false);
        }
        if let Some(user) = self.user_id()
            && tx
                .query_opt("SELECT id FROM users WHERE id = $1 FOR KEY SHARE", &[&user])
                .await?
                .is_none()
        {
            return Ok(false);
        }
        Ok(true)
    }
}

fn required_id(value: Option<&Value>) -> Result<Uuid, ScopeUnavailable> {
    let raw = value.and_then(Value::as_str).ok_or(ScopeUnavailable)?;
    Uuid::parse_str(raw).map_err(|_| ScopeUnavailable)
}

fn nullable_id(value: Option<&Value>) -> Result<Option<Uuid>, ScopeUnavailable> {
    match value {
        Some(Value::Null) => Ok(None),
        Some(value) => required_id(Some(value)).map(Some),
        None => Err(ScopeUnavailable),
    }
}
