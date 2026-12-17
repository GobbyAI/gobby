//! The ownership gate and workspace reference resolver the checkout write tools share.

use std::sync::Arc;

use crate::deletion::Kind;
use gobby_core::{
    admission::Caller,
    domain_error::{DomainError, DomainErrorClass},
    family::FamilyContext,
    machine::read_machine_id_from_home,
    postgres_pool::{Pool, Transaction, TransactionError},
    session_ref::python_uuid,
};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) fn failure(error: impl Into<String>) -> Value {
    json!({"success": false, "error": error.into()})
}

pub(crate) fn route_refusal(code: &str) -> Value {
    json!({"success": false, "error": code, "error_code": code, "stage": "none"})
}

pub(crate) fn machine_mismatch(kind: &str, id: Uuid, owner: Uuid, local: Uuid) -> Value {
    let label = match kind {
        "worktree" => "Worktree",
        "clone" => "Clone",
        _ => "Session",
    };
    json!({
        "success": false,
        "error": format!("{label} {id} belongs to machine {owner}, not current machine {local}"),
        "error_code": "machine_ownership_mismatch",
        "resource_kind": kind,
        "resource_id": id,
        "owner_machine_id": owner,
        "current_machine_id": local,
    })
}

/// Whom checkout admission judges: a route's caller, or a verified MCP caller mapped onto
/// the route arm Python's caller scope gives it. Only the MCP mapper builds `Owner` and
/// `Unbound`; no route caller converts into them.
#[derive(Clone)]
pub(crate) enum Principal {
    Route(Caller),
    /// A caller acting as this user, admitted as an API key for that user is.
    Owner(Uuid),
    /// Daemon-owned work with no bound caller scope, which skips the ownership check as
    /// break-glass does (`compat.py:485-489`).
    Unbound,
}

/// Who is calling and from where: the caller's user, whether a confined browser limits the
/// call to its project, and this machine.
#[derive(Clone, Copy)]
pub(crate) struct Gate {
    pub(crate) project: Uuid,
    pub(crate) confined: bool,
    pub(crate) owner: Option<Uuid>,
    pub(crate) local: Uuid,
}

/// Admit the caller and find the checkout store and this machine. `Err` is the response.
pub(crate) fn admit(
    context: &FamilyContext,
    project: Uuid,
    principal: &Principal,
) -> Result<(Arc<Pool>, Gate), Result<Value, DomainError>> {
    let caller = match principal {
        Principal::Route(caller) => caller,
        Principal::Owner(user) => return gate(context, project, Some(*user), false),
        Principal::Unbound => return gate(context, project, None, false),
    };
    let (owner, confined) = match caller {
        Caller::BreakGlass => (None, false),
        Caller::ApiKey { user_id, .. } | Caller::Browser { user_id } => {
            let Ok(owner) = user_id.parse() else {
                return Err(Ok(route_refusal("machine_not_owned")));
            };
            (Some(owner), false)
        }
        Caller::BrowserConfined(scope) if scope.project_id.parse() == Ok(project) => {
            let Ok(owner) = scope.user_id.parse() else {
                return Err(Ok(route_refusal("machine_not_owned")));
            };
            (Some(owner), true)
        }
        _ => return Err(Ok(route_refusal("machine_not_owned"))),
    };
    gate(context, project, owner, confined)
}

fn gate(
    context: &FamilyContext,
    project: Uuid,
    owner: Option<Uuid>,
    confined: bool,
) -> Result<(Arc<Pool>, Gate), Result<Value, DomainError>> {
    let Some(pool) = context.serve_pool() else {
        return Err(Err(DomainError::new(
            DomainErrorClass::Unavailable,
            "Checkout storage not available",
        )));
    };
    let Some(local) = read_machine_id_from_home(context.home())
        .ok()
        .and_then(|id| id.parse().ok())
    else {
        return Err(Ok(route_refusal("machine_not_found")));
    };
    Ok((
        pool,
        Gate {
            project,
            confined,
            owner,
            local,
        },
    ))
}

impl Gate {
    /// Refuse unless this machine is registered and the caller's user owns it.
    pub(crate) async fn machine(
        &self,
        tx: &Transaction<'_>,
    ) -> Result<Option<Value>, TransactionError> {
        let Some(machine) = tx
            .query_opt(
                "SELECT owner_user_id FROM machines WHERE id=$1 FOR SHARE",
                &[&self.local],
            )
            .await?
        else {
            return Ok(Some(route_refusal("machine_not_found")));
        };
        if self.owner.is_some() && machine.try_get::<_, Option<Uuid>>(0)? != self.owner {
            return Ok(Some(route_refusal("machine_not_owned")));
        }
        Ok(None)
    }
}

/// A resolved checkout row, locked for update until the transaction ends.
pub(crate) struct Resolved {
    pub(crate) id: Uuid,
    pub(crate) project: Uuid,
    pub(crate) branch: Option<String>,
    pub(crate) agent_session: Option<Uuid>,
}

/// Why a reference resolved to no usable row on this machine.
pub(crate) enum Refusal {
    /// The ownership gate refused before the tool body runs.
    Gate(Value),
    /// The tool body refuses: no row, a reference two local rows share, or another machine's row.
    Body(Value),
}

impl Refusal {
    pub(crate) fn into_value(self) -> Value {
        match self {
            Self::Gate(value) | Self::Body(value) => value,
        }
    }
}

/// Resolve a full id, or for a worktree a unique id prefix, and lock the row.
pub(crate) async fn resolve(
    tx: &Transaction<'_>,
    gate: &Gate,
    kind: Kind,
    reference: &str,
) -> Result<Result<Resolved, Refusal>, TransactionError> {
    let table = match kind {
        Kind::Worktree => "worktrees",
        Kind::Clone => "clones",
    };
    let reference = match kind {
        Kind::Worktree => reference.trim(),
        Kind::Clone => reference,
    };
    let exact = python_uuid(reference).and_then(|id| id.parse::<Uuid>().ok());
    let prefix = if matches!(kind, Kind::Worktree)
        && exact.is_none()
        && !reference.is_empty()
        && reference
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    {
        Some(reference)
    } else {
        None
    };
    let missing = || {
        Refusal::Body(match kind {
            Kind::Worktree => failure(format!(
                "Worktree '{}' not found",
                exact.map_or_else(|| reference.to_owned(), |id| id.to_string())
            )),
            Kind::Clone => failure(format!("Clone not found: {reference}")),
        })
    };
    if exact.is_none() && prefix.is_none() {
        return Ok(Err(missing()));
    }
    let scope = gate.confined.then_some(gate.project);
    let rows = tx.query(
        &format!("SELECT w.id,w.project_id,w.machine_id,w.branch_name,w.agent_session_id,m.owner_user_id FROM {table} w JOIN machines m ON m.id=w.machine_id WHERE ($3::uuid IS NULL OR w.project_id=$3) AND (w.id=$1 OR starts_with(w.id::text,$2)) ORDER BY w.id LIMIT 2 FOR UPDATE OF w FOR SHARE OF m"),
        &[&exact, &prefix, &scope],
    ).await?;
    let row = match rows.as_slice() {
        [row] => row,
        [] => return Ok(Err(missing())),
        [first, second, ..] => {
            if first.try_get::<_, Uuid>(2)? != gate.local
                || second.try_get::<_, Uuid>(2)? != gate.local
            {
                return Ok(Err(Refusal::Gate(json!({
                    "success": false,
                    "error": "Ambiguous workspace reference; pass the full workspace UUID to disambiguate.",
                    "error_code": "ambiguous_reference",
                    "stage": "none",
                }))));
            }
            let first: Uuid = first.try_get(0)?;
            let second: Uuid = second.try_get(0)?;
            return Ok(Err(Refusal::Body(failure(format!(
                "Ambiguous worktree reference '{reference}' matches: {first}, {second}. Pass the full worktree UUID to disambiguate."
            )))));
        }
    };
    let id: Uuid = row.try_get(0)?;
    let machine: Uuid = row.try_get(2)?;
    if gate.owner.is_some() && row.try_get::<_, Option<Uuid>>(5)? != gate.owner {
        return Ok(Err(Refusal::Gate(route_refusal("machine_not_owned"))));
    }
    if machine != gate.local {
        return Ok(Err(Refusal::Body(machine_mismatch(
            kind.name(),
            id,
            machine,
            gate.local,
        ))));
    }
    Ok(Ok(Resolved {
        id,
        project: row.try_get(1)?,
        branch: row.try_get(3)?,
        agent_session: row.try_get(4)?,
    }))
}
