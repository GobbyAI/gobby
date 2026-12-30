use super::{Kind, Reader, invalid, optional_uuid, pluck};
use crate::checkout_gate::Principal;
use gobby_core::{
    admission::Caller,
    domain_error::{DomainError, DomainErrorClass},
    family::FamilyContext,
};
use serde_json::{Value, json};
use uuid::Uuid;

const ROSTER_LIMIT: i64 = 50;

pub(super) async fn read(
    ctx: &FamilyContext,
    caller: &Caller,
    query: Option<&str>,
) -> Result<Value, DomainError> {
    let refused = || DomainError::new(DomainErrorClass::Forbidden, "Local operator key required");
    let Caller::ApiKey {
        user_id,
        machine_id,
        ..
    } = caller
    else {
        return Err(refused());
    };
    let user = user_id.parse::<Uuid>().map_err(|_| refused())?;
    let machine = machine_id.parse::<Uuid>().map_err(|_| refused())?;
    let reader = Reader::new(ctx, &Principal::Unbound)?;
    if machine != reader.local {
        return Err(refused());
    }

    let mut project = None;
    let mut status = None;
    let mut worktree_id = None;
    for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        match key.as_ref() {
            "project_id" => project = Some(value),
            "status" => status = Some(value),
            "worktree_id" => worktree_id = Some(value),
            _ => {}
        }
    }
    if let Some(reference) = worktree_id {
        let id = reference
            .parse()
            .map_err(|_| invalid("Invalid worktree UUID"))?;
        return exact(&reader, id, user).await;
    }
    let rows = reader
        .list(
            Kind::Worktree,
            optional_uuid(project.as_deref())?,
            machine,
            status.as_deref(),
            None,
            Some(ROSTER_LIMIT),
        )
        .await?;
    let worktrees: Vec<_> = rows
        .iter()
        .map(|row| pluck(row, super::WORKTREE_ROW))
        .collect();
    Ok(json!({"worktrees": worktrees}))
}

async fn exact(reader: &Reader<'_>, id: Uuid, user: Uuid) -> Result<Value, DomainError> {
    let client = reader.pool.get().await.map_err(DomainError::internal)?;
    let row = client
        .query_opt(
            "SELECT w.machine_id, CASE WHEN w.machine_id = $2 THEN to_jsonb(w) END
             FROM worktrees w JOIN machines m ON m.id = w.machine_id
             WHERE w.id = $1 AND (w.machine_id = $2 OR m.owner_user_id = $3)",
            &[&id, &reader.local, &user],
        )
        .await
        .map_err(DomainError::internal)?;
    let Some(row) = row else {
        return Ok(json!({"worktree": null}));
    };
    let worktree = row.get::<_, Option<Value>>(1);
    if let Some(worktree) = worktree {
        return Ok(json!({"worktree": pluck(&worktree, super::WORKTREE_ROW)}));
    }

    let owner: Uuid = row.get(0);
    let local = reader.local;
    Ok(json!({
        "success": false,
        "error": format!("Worktree {id} belongs to machine {owner}, not current machine {local}"),
        "error_code": "machine_ownership_mismatch",
        "resource_kind": "worktree",
        "resource_id": id,
        "owner_machine_id": owner,
        "current_machine_id": local,
    }))
}
