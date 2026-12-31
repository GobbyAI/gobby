//! The project reads: the two inventories, one project, and its checkout on this machine.

mod checkouts;
pub(crate) use checkouts::check_proxied as check_checkout_proxied;
pub mod cwd_marker_checkout;
#[cfg(unix)]
mod initialize;
mod mcp;
#[cfg(unix)]
mod metadata_lock;
pub mod model_policy;
pub mod purge;
mod read;
mod repository;
mod update;
pub(crate) use update::{check_proxied as check_update_proxied, check_soft_delete_proxied};
#[cfg(unix)]
pub mod update_recovery;
#[cfg(unix)]
pub(crate) mod verification_route;

pub use checkouts::{CheckoutMutationError, register_admitted_checkout};
#[cfg(unix)]
pub use initialize::{InitializedProject, initialize_local};
pub use mcp::hub_tools;

use std::convert::Infallible;
use std::future::ready;
use std::sync::Arc;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Method, Request, Response, StatusCode};
use gobby_core::admission::{
    Admission, Caller, LauncherScope, Refusal, of, query_pairs, scoped_get, scoped_list,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{PathMatch, RouteClaim};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::attachments::database;
use crate::checkout_write::read_bounded_fields;
use crate::services::ProjectServices;
use crate::user_document::{Refused, admitted, claim, reply};
use read::{Times, checkout};
use repository::{CheckoutMachine, ProjectRow, Selection, machine_owner, projects};

/// The inventory route.
pub const PATH: &str = "/api/projects";
/// The file browser's inventory route.
pub const FILES_PATH: &str = "/api/files/projects";

/// What the paths that address one project start with. A claim cannot match an id in a path,
/// so [`serve`] passes on every other path below it.
const BELOW: &str = "/api/projects/";
const INIT: &str = "/api/projects/init";
// Match the native JSON request cap used by authentication.
const MUTATION_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// The native rows, answered after the refusal gate and the credential check.
pub const CLAIMS: &[RouteClaim] = &[
    claim(Method::GET, PathMatch::Exact(PATH)),
    claim(Method::GET, PathMatch::RawPrefix(BELOW)),
    claim(Method::GET, PathMatch::Exact(FILES_PATH)),
    claim(Method::POST, PathMatch::RawPrefix(BELOW)),
    claim(Method::PUT, PathMatch::RawPrefix(BELOW)),
    claim(Method::PATCH, PathMatch::RawPrefix(BELOW)),
    claim(Method::DELETE, PathMatch::RawPrefix(BELOW)),
];

/// A read. An id that is not a UUID names no project.
#[derive(Clone, Copy)]
enum Route {
    List,
    Files,
    Project(Option<Uuid>),
    Checkout(Option<Uuid>),
}

impl Route {
    fn of(path: &str) -> Option<Self> {
        match path {
            PATH => return Some(Self::List),
            FILES_PATH => return Some(Self::Files),
            _ => {}
        }
        let rest: Vec<&str> = path.strip_prefix(BELOW)?.split('/').collect();
        match rest.as_slice() {
            [""] | ["", _] => None,
            [id] => Some(Self::Project(Uuid::parse_str(id).ok())),
            [id, "checkouts"] => Some(Self::Checkout(Uuid::parse_str(id).ok())),
            _ => None,
        }
    }
}

/// Answers the claimed request, or returns one that names no read.
pub async fn serve(
    services: Option<&ProjectServices>,
    request: Request<Body>,
) -> Result<Request<Body>, Box<Response<Body>>> {
    if request.method() == Method::POST {
        return serve_mutation(services, request).await;
    }
    if matches!(
        *request.method(),
        Method::PUT | Method::PATCH | Method::DELETE
    ) {
        let Some(id) = request
            .uri()
            .path()
            .strip_prefix(BELOW)
            .filter(|id| !id.is_empty() && !id.contains('/'))
            .map(|id| Uuid::parse_str(id).ok())
        else {
            return Ok(request);
        };
        return serve_update(services, request, id).await;
    }
    if request.method() != Method::GET {
        return Ok(request);
    }
    let Some(route) = Route::of(request.uri().path()) else {
        return Ok(request);
    };
    let (parts, _) = request.into_parts();
    let services = admitted(services, &parts).map_err(|refusal| refusal.into_response())?;
    let pool = services.serve_pool().ok_or_else(|| {
        Refused::detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Session manager not available",
        )
        .into_response()
    })?;
    let body = match route {
        Route::List => list(services, pool, &parts).await,
        Route::Files => {
            let machine = this_machine(services);
            inventory(pool, &parts, Selection::LiveAndPersonal, machine, Times::Z).await
        }
        Route::Project(id) => match one(services, pool, &parts, id).await {
            Ok(row) => read::materialize(pool, &row, Times::Z, true)
                .await
                .map_err(|refused| Box::new(refused.into_response())),
            Err(refused) => Err(refused),
        },
        Route::Checkout(id) => one(services, pool, &parts, id)
            .await
            .map(|row| json!({ "checkout": checkout(&row) })),
    }?;
    Err(Box::new(reply(StatusCode::OK, &body)))
}

enum CheckoutMutation {
    Init,
    Checkout(Uuid, Option<String>),
    MissingProject,
}

fn checkout_mutation(path: &str) -> Option<CheckoutMutation> {
    if path == INIT {
        return Some(CheckoutMutation::Init);
    }
    let segments: Vec<_> = path.strip_prefix(BELOW)?.split('/').collect();
    let (id, machine) = match segments.as_slice() {
        [id, "checkouts"] if !id.is_empty() => (*id, None),
        [id, "checkouts", machine, "rebind"] if !id.is_empty() && !machine.is_empty() => {
            (*id, Some((*machine).to_owned()))
        }
        _ => return None,
    };
    Some(match Uuid::parse_str(id) {
        Ok(id) => CheckoutMutation::Checkout(id, machine),
        Err(_) => CheckoutMutation::MissingProject,
    })
}

async fn serve_mutation(
    services: Option<&ProjectServices>,
    request: Request<Body>,
) -> Result<Request<Body>, Box<Response<Body>>> {
    if let Some(project) = purge::project_in_path(request.uri().path()) {
        let project = project.to_owned();
        let (parts, _) = request.into_parts();
        return Err(Box::new(purge::serve(services, &parts, project).await));
    }
    #[cfg(unix)]
    if let Some(project) = verification_route::project_in_path(request.uri().path()) {
        let project = project.to_owned();
        let (parts, body) = request.into_parts();
        return Err(Box::new(
            verification_route::serve(services, &parts, body, project).await,
        ));
    }
    let Some(route) = checkout_mutation(request.uri().path()) else {
        return Ok(request);
    };
    let (parts, body) = request.into_parts();
    let (services, pool) = mutation_access(services, &parts).await?;
    let result = match route {
        #[cfg(not(unix))]
        CheckoutMutation::Init => {
            return Err(Box::new(
                Refused::detail(
                    StatusCode::NOT_IMPLEMENTED,
                    "Project marker writes are unavailable on this platform",
                )
                .into_response(),
            ));
        }
        #[cfg(unix)]
        CheckoutMutation::Init => {
            let [root] =
                read_bounded_fields(&parts.headers, body, ["path"], MUTATION_BODY_LIMIT).await?;
            initialize::initialize(services, pool, &parts, root)
                .await
                .map(|payload| (StatusCode::OK, payload))
        }
        CheckoutMutation::Checkout(id, machine) => {
            let [root] =
                read_bounded_fields(&parts.headers, body, ["root_path"], MUTATION_BODY_LIMIT)
                    .await?;
            checkouts::change_local(services, pool, &parts, id, &root, machine.as_deref()).await
        }
        CheckoutMutation::MissingProject => {
            read_bounded_fields(&parts.headers, body, ["root_path"], MUTATION_BODY_LIMIT).await?;
            Err(CheckoutMutationError::ProjectNotFound)
        }
    };
    Err(Box::new(match result {
        Ok((status, payload)) => reply(status, &payload),
        Err(error) => error.into_response(),
    }))
}

async fn mutation_access<'a>(
    services: Option<&'a ProjectServices>,
    parts: &Parts,
) -> Result<(&'a ProjectServices, &'a Arc<Pool>), Box<Response<Body>>> {
    if matches!(of(parts), Admission::Admitted(Caller::BrowserConfined(_))) {
        return Err(Box::new(
            Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden")).into_response(),
        ));
    }
    let services = admitted(services, parts).map_err(|refusal| refusal.into_response())?;
    let pool = services.serve_pool().ok_or_else(|| {
        Refused::detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Session manager not available",
        )
        .into_response()
    })?;
    require_owned(pool, parts, None, services.hub_machine_id()).await?;
    Ok((services, pool))
}

async fn serve_update(
    services: Option<&ProjectServices>,
    request: Request<Body>,
    id: Option<Uuid>,
) -> Result<Request<Body>, Box<Response<Body>>> {
    let (parts, body) = request.into_parts();
    let (services, pool) = mutation_access(services, &parts).await?;
    let row = one(services, pool, &parts, id).await?;
    let id = id.ok_or_else(|| update::not_found().into_response())?;
    if parts.method == Method::DELETE {
        update::soft_delete(pool, id).await?;
        return Err(Box::new(reply(
            StatusCode::OK,
            &json!({"status": "deleted", "id": row.id}),
        )));
    }

    let changes = update::Changes::read(&parts.headers, body, MUTATION_BODY_LIMIT).await?;
    let name_changed = changes.rename_requested();
    let root = row
        .checkout
        .as_ref()
        .map(|checkout| checkout.root_path.as_str());
    update::apply(pool, id, this_machine(services).id, root, changes).await?;
    let row = if name_changed {
        one(services, pool, &parts, Some(id)).await?
    } else {
        row
    };
    let payload = read::materialize(pool, &row, Times::Offset, true)
        .await
        .map_err(Refused::into_response)?;
    Err(Box::new(reply(StatusCode::OK, &payload)))
}

/// This daemon's checkouts, for every project.
fn this_machine(services: &ProjectServices) -> CheckoutMachine {
    CheckoutMachine {
        id: services
            .hub_machine_id()
            .and_then(|id| Uuid::parse_str(id).ok()),
        required: false,
    }
}

/// The inventory of the machine the query names, or of this one. Another machine lists only the
/// projects it has a checkout of. Only `include_deleted=true` adds the deleted projects.
async fn list(
    services: &ProjectServices,
    pool: &std::sync::Arc<Pool>,
    parts: &Parts,
) -> Result<Value, Box<Response<Body>>> {
    let query = query_pairs(parts.uri.query().unwrap_or_default());
    let last = |key: &str| {
        query
            .iter()
            .rfind(|(name, _)| name == key)
            .map(|(_, value)| value.to_string())
    };
    let requested = last("machine_id");
    let selection = if last("include_deleted").as_deref() == Some("true") {
        Selection::LiveAndDeleted
    } else {
        Selection::Live
    };
    let local = services.hub_machine_id();
    require_owned(pool, parts, requested.as_deref(), local).await?;
    let machine = match requested.as_deref() {
        Some(other) if Some(other) != local => CheckoutMachine {
            id: Some(machine_uuid(other).map_err(Refused::into_response)?),
            required: true,
        },
        _ => this_machine(services),
    };
    inventory(pool, parts, selection, machine, Times::Offset).await
}

/// The selected projects the caller may read. No file is opened for a project the guard dropped,
/// or for a checkout on another machine, whose path names nothing here.
async fn inventory(
    pool: &std::sync::Arc<Pool>,
    parts: &Parts,
    selection: Selection,
    machine: CheckoutMachine,
    times: Times,
) -> Result<Value, Box<Response<Body>>> {
    let rows = projects(pool, selection, machine)
        .await
        .map_err(|error| database(error).into_response())?;
    let rows = rows.into_iter().map(|row| {
        let project = Some(row.id.clone());
        (row, project)
    });
    let rows = scoped_list(parts, |_| ready(Ok::<_, Infallible>(rows.collect())))
        .await
        .map_err(|refusal| refusal.into_response())?;
    let mut payloads = Vec::with_capacity(rows.len());
    for row in rows {
        payloads.push(
            read::materialize(pool, row.get(), times, !machine.required)
                .await
                .map_err(Refused::into_response)?,
        );
    }
    Ok(Value::Array(payloads))
}

/// The project `id` names, with its checkout on this machine. A project the caller may not read
/// answers as a missing one.
async fn one(
    services: &ProjectServices,
    pool: &Pool,
    parts: &Parts,
    id: Option<Uuid>,
) -> Result<ProjectRow, Box<Response<Body>>> {
    let row = match id {
        Some(id) => projects(pool, Selection::One(id), this_machine(services))
            .await
            .map_err(|error| database(error).into_response())?
            .pop(),
        None => None,
    };
    let found = row.map(|row| {
        let project = Some(row.id.clone());
        (row, project)
    });
    match scoped_get(parts, || ready(Ok::<_, Infallible>(found))).await {
        Ok(row) => Ok(row.into_inner()),
        Err(refusal) if refusal.status == StatusCode::NOT_FOUND => Err(Box::new(
            Refused::detail(StatusCode::NOT_FOUND, "Project not found").into_response(),
        )),
        Err(refusal) => Err(Box::new(refusal.into_response())),
    }
}

/// Refuses a machine the caller's user does not own. No machine, or an empty one, means this
/// one. A break-glass or internal caller is bound to no user and passes.
async fn require_owned(
    pool: &Pool,
    parts: &Parts,
    requested: Option<&str>,
    local: Option<&str>,
) -> Result<(), Box<Response<Body>>> {
    let Admission::Admitted(caller) = of(parts) else {
        return Err(machine_refused("machine_not_owned"));
    };
    let agent_owner = match caller {
        // An owner that cannot be looked up is no user, which is refused below.
        Caller::Agent(claims) => match Uuid::parse_str(&claims.machine_id) {
            Ok(id) => machine_owner(pool, id).await.ok().flatten(),
            Err(_) => None,
        },
        _ => None,
    };
    let Caller::DaemonOwned {
        launcher: LauncherScope::Bound { user_id, .. },
        ..
    } = Caller::daemon_owned(Some(caller), agent_owner, None)
    else {
        return Ok(());
    };
    let Some(user_id) = user_id else {
        return Err(machine_refused("machine_not_owned"));
    };
    let machine = requested
        .filter(|id| !id.is_empty())
        .or(local)
        .ok_or_else(|| Refused::Internal("this machine's id is unknown".into()))
        .and_then(machine_uuid)
        .map_err(Refused::into_response)?;
    match machine_owner(pool, machine).await {
        Ok(Some(owner)) if owner == user_id => Ok(()),
        Ok(Some(_)) => Err(machine_refused("machine_not_owned")),
        Ok(None) => Err(machine_refused("machine_not_found")),
        Err(error) => Err(Box::new(database(error).into_response())),
    }
}

/// Python raises on a machine id that is not a UUID, so it is an internal error here too.
fn machine_uuid(id: &str) -> Result<Uuid, Refused> {
    Uuid::parse_str(id).map_err(|_| Refused::Internal("the machine id is not a UUID".into()))
}

fn protected_project_name(name: &str) -> bool {
    matches!(
        name,
        "_orphaned" | "_migrated" | "_personal" | "_global" | "gobby"
    )
}

fn machine_refused(code: &str) -> Box<Response<Body>> {
    Box::new(reply(
        StatusCode::FORBIDDEN,
        &json!({"success": false, "error": code, "error_code": code, "stage": "none"}),
    ))
}

#[cfg(test)]
mod tests {
    use gobby_core::admission::BrowserScope as _;

    use super::*;
    use crate::scope::ProjectsScope;

    #[tokio::test]
    async fn paths_that_name_no_read_are_passed_on() {
        for path in [
            "/api/projects/",
            "/api/projects//checkouts",
            "/api/projects/a/",
            "/api/projects/a/checkouts/b",
            "/api/projects/a/purge",
        ] {
            assert!(
                CLAIMS
                    .iter()
                    .any(|row| row.matches(&Method::GET, path, false)),
                "{path} is claimed"
            );
            let request = Request::builder().uri(path).body(Body::empty()).unwrap();
            let passed = serve(None, request).await.expect("it is passed on");
            assert_eq!(passed.uri().path(), path);
            // The front door refuses a confined caller a route the scope does not name.
            assert_eq!(
                ProjectsScope.object_scope(&Method::GET, path),
                None,
                "{path}"
            );
        }
    }

    /// Python should answer 500 to both spellings: PostgreSQL refuses the first, and the second
    /// reads as a node number.
    #[test]
    fn unusual_id_spellings_are_read_as_uuids() {
        let id = Uuid::from_u128(0x1234_5678_9012_3456_7890_1234_5678_9012);
        let route = Route::of(&format!("{BELOW}{}", id.urn()));
        assert!(matches!(route, Some(Route::Project(Some(found))) if found == id));
        assert_eq!(machine_uuid("12345678901234567890123456789012"), Ok(id));
        assert!(matches!(machine_uuid("12"), Err(Refused::Internal(_))));
    }
}
