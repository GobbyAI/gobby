//! Typed MCP checkout entry point.

use crate::{
    checkout_attribution,
    checkout_gate::Principal,
    checkout_queries, checkout_status, checkout_sync,
    deletion::{self, Kind, Options, Outcome},
    effects::LocalRemovalSurface,
};
use gobby_core::{
    admission::Caller,
    domain_error::{DomainError, DomainErrorClass},
    family::FamilyContext,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// Current session established by the request dispatcher.
pub struct VerifiedCurrentSession(Uuid);

impl VerifiedCurrentSession {
    /// Construct from a verified dispatch identity, separate from tool arguments.
    pub fn from_verified_dispatch(id: Uuid) -> Self {
        Self(id)
    }

    pub fn id(&self) -> Uuid {
        self.0
    }
}

/// Call the checkout tool with an identity supplied by verified dispatch.
pub async fn call_with_session(
    context: &FamilyContext,
    project: Uuid,
    caller: &Caller,
    session: VerifiedCurrentSession,
    server: &str,
    tool: &str,
    arguments: &Value,
) -> Result<Value, DomainError> {
    dispatch(
        context,
        Some(project),
        &Principal::Route(caller.clone()),
        Some(session.id()),
        server,
        tool,
        arguments,
    )
    .await
}

/// Call a checkout tool without an authenticated current session.
pub async fn call(
    context: &FamilyContext,
    project: Uuid,
    caller: &Caller,
    server: &str,
    tool: &str,
    arguments: &Value,
) -> Result<Value, DomainError> {
    let caller = Principal::Route(caller.clone());
    dispatch(
        context,
        Some(project),
        &caller,
        None,
        server,
        tool,
        arguments,
    )
    .await
}

/// Call a checkout tool for an admitted principal and the current session, if any. Without a
/// project the caller is never confined to one, a tool addresses its row by id, and a tool
/// that needs the project itself has been refused (`checkout_tools::serve`).
pub(crate) async fn dispatch(
    context: &FamilyContext,
    project: Option<Uuid>,
    caller: &Principal,
    session: Option<Uuid>,
    server: &str,
    tool: &str,
    arguments: &Value,
) -> Result<Value, DomainError> {
    if (server, tool) == ("gobby-worktrees", "create_worktree") {
        return crate::checkout_create::mcp(context, project, caller, session, arguments).await;
    }
    #[cfg(unix)]
    if (server, tool) == ("gobby-clones", "create_clone") {
        return crate::checkout_clone::mcp(context, project, caller, session, arguments).await;
    }
    // The nil id names no project: a query bound to it matches no row, as Python's NULL does.
    let scope = project.unwrap_or(Uuid::nil());
    if let Some(result) =
        crate::checkout_cleanup::mcp(context, scope, caller, server, tool, arguments).await
    {
        return result;
    }
    if let Some(result) =
        checkout_attribution::mcp(context, project, caller, session, server, tool, arguments).await
    {
        return result;
    }
    if let Some(result) =
        checkout_queries::mcp(context, project, caller, server, tool, arguments).await
    {
        return result;
    }
    if let Some(result) =
        checkout_status::mcp(context, scope, caller, session, server, tool, arguments).await
    {
        return result;
    }
    if let Some(result) = checkout_sync::mcp(context, scope, caller, server, tool, arguments).await
    {
        return result;
    }
    if let Some(result) =
        crate::checkout_merge::mcp(context, scope, caller, server, tool, arguments).await
    {
        return result;
    }
    let kind = match (server, tool) {
        ("gobby-worktrees", "delete_worktree") => Kind::Worktree,
        ("gobby-clones", "delete_clone") => Kind::Clone,
        _ => {
            return Err(DomainError::new(
                DomainErrorClass::Missing,
                "unknown checkout tool",
            ));
        }
    };
    let id_key = format!("{}_id", kind.name());
    let path_key = format!("{}_path", kind.name());
    let id = arguments.get(&id_key).and_then(Value::as_str);
    if let Some(force) = arguments.get("force")
        && !force.is_boolean()
    {
        let mut properties = match kind {
            Kind::Worktree => {
                json!({"worktree_id":{"type":"string"},"worktree_path":{"type":"string"},"force":{"type":"boolean","default":false},"force_delete_branch":{"type":"boolean","default":false},"project_path":{"type":"string"},"merged_into":{"type":"string","description":"Local final landing branch for verified deletion; defaults to the stored base"}})
            }
            Kind::Clone => {
                json!({"clone_id":{"type":"string","description":"Clone ID to delete"},"clone_path":{"type":"string","description":"Managed clone path to adopt and delete"},"force":{"type":"boolean","description":"Force deletion even with uncommitted changes","default":false}})
            }
        };
        let type_name = match force {
            Value::Null => "null",
            Value::String(_) => "string",
            Value::Number(_) => "number",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
            Value::Bool(_) => unreachable!(),
        };
        let validation =
            format!("Invalid type for parameter 'force': expected boolean, got {type_name}");
        let schema = json!({"type":"object","properties":properties.take(),"oneOf":[{"required":[id_key],"not":{"required":[path_key]}},{"required":[path_key],"not":{"required":[id_key]}}]});
        return Ok(
            json!({"success":false,"error":format!("Invalid arguments: {}", json!([validation])),"error_code":"INVALID_ARGUMENTS","validation_errors":[validation],"server_name":server,"tool_name":tool,"hint":"Review the schema for the accepted arguments.","schema":schema}),
        );
    }

    let path = arguments.get(&path_key).and_then(Value::as_str);
    if id.is_some() == path.is_some() {
        return Ok(
            json!({"success":false,"error": format!("Provide exactly one of {id_key} or {path_key}")}),
        );
    }
    let project_path = arguments.get("project_path").and_then(Value::as_str);
    let id =
        match deletion::resolve_reference(context, kind, project, caller, id, path, project_path)
            .await?
        {
            Ok(id) => id,
            Err(error) => return Ok(json!({"success":false,"error":error})),
        };

    let options = Options {
        force: arguments
            .get("force")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        force_delete_branch: arguments
            .get("force_delete_branch")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        merged_into: arguments
            .get("merged_into")
            .and_then(Value::as_str)
            .map(str::to_owned),
    };
    match deletion::delete(
        context,
        kind,
        id,
        project.filter(|_| path.is_some()),
        Some(caller),
        options,
        LocalRemovalSurface::Mcp,
    )
    .await?
    {
        Outcome::Missing => Ok(match kind {
            Kind::Worktree => json!({"already_deleted":true}),
            Kind::Clone => json!({"success":false,"error":format!("Clone not found: {id}")}),
        }),
        Outcome::Removed {
            id,
            project,
            machine,
            branch,
            path,
            artifacts,
            remote,
        } => Ok(if remote {
            json!({"success":true,"machine_id":machine})
        } else {
            match kind {
                Kind::Clone => json!({"message":format!("Deleted clone {id}")}),
                Kind::Worktree => {
                    json!({"artifact_refs_cleared":artifacts,"event":{"event_type":"worktree_deleted","worktree_id":id,"project_id":project,"branch_name":branch,"worktree_path":path,"artifact_refs_cleared":artifacts}})
                }
            }
        }),
        Outcome::Refused(value) | Outcome::Incomplete(value) => Ok(value),
    }
}
