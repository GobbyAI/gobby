//! `POST /api/source-control/worktrees` (`source_control_worktrees.py:142-176`): a client
//! worktree with no task, ownership check, frozen check, pin or hooks. The body is
//! validated as FastAPI validates `CreateClientWorktreeRequest`, refs as `_validate_git_ref`
//! (`source_control.py:55-61`), and the project as `_resolve_project`
//! (`source_control_git.py:99-144`).

use axum::body::{Body, to_bytes};
use axum::http::StatusCode;
use gobby_core::family::FamilyContext;
use gobby_core::session_ref::python_uuid;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::git::py_repr;
use super::{Plan, checkout_root, create, effects, local_machine};
use crate::checkout_queries::{WORKTREE_ROW, pluck};

pub(crate) const HTTP_PATH: &str = "/api/source-control/worktrees";

/// The largest body read.
const BODY_LIMIT: usize = 64 * 1024;

/// Projects that never own a checkout, answered as unknown (`CHECKOUT_FREE_PROJECT_IDS`).
const CHECKOUT_FREE: [&str; 4] = [
    "00000000-0000-0000-0000-000000000000",
    "00000000-0000-0000-0000-000000000001",
    "00000000-0000-0000-0000-000000000002",
    gobby_core::project::PERSONAL_PROJECT_ID,
];

fn detail(message: impl Into<Value>) -> Value {
    json!({"detail": message.into()})
}

/// The create's status and body.
pub(crate) async fn http(ctx: Option<&FamilyContext>, body: Body) -> (StatusCode, Value) {
    let request = match to_bytes(body, BODY_LIMIT).await {
        Ok(bytes) => match parse(&bytes) {
            Ok(request) => request,
            Err(errors) => return (StatusCode::UNPROCESSABLE_ENTITY, detail(errors)),
        },
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                detail("There was an error parsing the body"),
            );
        }
    };
    let refs = [
        Some(("branch_name", request.branch_name.as_str())),
        request
            .base_branch
            .as_deref()
            .map(|base| ("base_branch", base)),
    ];
    for (param, reference) in refs.into_iter().flatten() {
        if !valid_ref(reference) {
            return (
                StatusCode::BAD_REQUEST,
                detail(format!(
                    "Invalid git ref for {param}: {}",
                    py_repr(reference)
                )),
            );
        }
    }
    let Some((ctx, pool)) = ctx.and_then(|ctx| Some((ctx, ctx.serve_pool()?))) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            detail("Worktree storage not available"),
        );
    };
    let (Some(effects), Some(local)) = (effects(ctx), local_machine(ctx)) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            detail("Checkout tools are not active"),
        );
    };
    let project = match project(&pool, &request.project_id).await {
        Ok(Some(project)) => project,
        Ok(None) => return (StatusCode::NOT_FOUND, detail("Project not found")),
        Err(error) => return (StatusCode::INTERNAL_SERVER_ERROR, detail(error)),
    };
    let repo = match checkout_root(&pool, local, project).await {
        Ok(Some(repo)) => repo,
        Ok(None) => {
            return (
                StatusCode::CONFLICT,
                detail(json!({
                    "error": "CheckoutNotFoundError",
                    "message": format!("no checkout for machine {local} project {project}"),
                })),
            );
        }
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                detail(error.message().to_owned()),
            );
        }
    };
    let plan = Plan {
        pool,
        effects,
        home: ctx.home().to_path_buf(),
        local,
        project,
        repo,
        branch: &request.branch_name,
        base: request.base_branch.as_deref(),
        worktree_path: None,
        create_branch: true,
        task: None,
        role: "client",
        pin: false,
    };
    match create(plan).await {
        Ok(Ok(row)) => (StatusCode::OK, pluck(&row, WORKTREE_ROW)),
        Ok(Err(failure)) => (
            if failure.code == "branch_conflict" {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            },
            detail(json!({"error_code": failure.code, "message": failure.error})),
        ),
        Err(error) => (
            gobby_core::domain_error::http::status(error.class()),
            detail(error.message().to_owned()),
        ),
    }
}

/// `_resolve_project` for a named project: a known project that can own a checkout.
async fn project(
    pool: &gobby_core::postgres_pool::Pool,
    reference: &str,
) -> Result<Option<Uuid>, String> {
    let Some(id) = python_uuid(reference).and_then(|id| id.parse::<Uuid>().ok()) else {
        return Ok(None);
    };
    if CHECKOUT_FREE.contains(&id.to_string().as_str()) {
        return Ok(None);
    }
    let conn = pool.get().await.map_err(|error| error.to_string())?;
    let found = conn
        .query_opt("SELECT 1 FROM projects WHERE id=$1", &[&id])
        .await
        .map_err(|error| error.to_string())?;
    Ok(found.map(|_| id))
}

/// Python's `_validate_git_ref`.
fn valid_ref(reference: &str) -> bool {
    !reference.is_empty()
        && !reference.contains("..")
        && !reference.starts_with('-')
        && reference
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b'-'))
}

/// `CreateClientWorktreeRequest`.
struct Request {
    project_id: String,
    branch_name: String,
    base_branch: Option<String>,
}

/// The body as FastAPI validates it, or its 422 errors.
fn parse(bytes: &[u8]) -> Result<Request, Value> {
    let value: Value = if bytes.is_empty() {
        return Err(json!([
            {"type": "missing", "loc": ["body"], "msg": "Field required", "input": null}
        ]));
    } else {
        serde_json::from_slice(bytes).map_err(|error| {
            json!([{
                "type": "json_invalid",
                "loc": ["body", error.column().saturating_sub(1)],
                "msg": "JSON decode error",
                "input": {},
                "ctx": {"error": "Invalid JSON"},
            }])
        })?
    };
    let Value::Object(fields) = value else {
        return Err(json!([{
            "type": "model_attributes_type",
            "loc": ["body"],
            "msg": "Input should be a valid dictionary or object to extract fields from",
            "input": value,
        }]));
    };
    let mut errors = Vec::new();
    let project_id = string(&fields, "project_id", &mut errors);
    let branch_name = string(&fields, "branch_name", &mut errors);
    let base_branch = match fields.get("base_branch") {
        None | Some(Value::Null) => None,
        Some(Value::String(base)) => Some(base.clone()),
        Some(other) => {
            errors.push(json!({
                "type": "string_type",
                "loc": ["body", "base_branch"],
                "msg": "Input should be a valid string",
                "input": other,
            }));
            None
        }
    };
    match fields.get("workspace_role") {
        Some(Value::String(role)) if role == "client" => {}
        Some(other) => errors.push(json!({
            "type": "literal_error",
            "loc": ["body", "workspace_role"],
            "msg": "Input should be 'client'",
            "input": other,
            "ctx": {"expected": "'client'"},
        })),
        None => errors.push(missing(&fields, "workspace_role")),
    }
    if !errors.is_empty() {
        return Err(Value::Array(errors));
    }
    Ok(Request {
        project_id,
        branch_name,
        base_branch,
    })
}

fn missing(fields: &Map<String, Value>, name: &str) -> Value {
    json!({"type": "missing", "loc": ["body", name], "msg": "Field required", "input": fields})
}

fn string(fields: &Map<String, Value>, name: &str, errors: &mut Vec<Value>) -> String {
    match fields.get(name) {
        Some(Value::String(value)) => value.clone(),
        Some(other) => {
            errors.push(json!({
                "type": "string_type",
                "loc": ["body", name],
                "msg": "Input should be a valid string",
                "input": other,
            }));
            String::new()
        }
        None => {
            errors.push(missing(fields, name));
            String::new()
        }
    }
}
