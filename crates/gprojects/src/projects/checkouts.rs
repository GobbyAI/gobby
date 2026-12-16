//! Checkout writes shared by local REST and the hub's admitted node registration.

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Response, StatusCode};
use gobby_core::admission::{Admission, Caller, of};
use gobby_core::domain_error::{DomainError, DomainErrorClass, http};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::ProxiedCheck;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::attachments::database;
use crate::checkout_files::CHECKOUT_FREE;
use crate::checkout_write::parse_fields;
use crate::services::ProjectServices;
use crate::user_document::{Refused, reply};

use super::cwd_marker_checkout::{
    CheckoutRegistrationError, RegistrationContext, validate_checkout_root,
};
use super::repository::{CheckoutWrite, write_checkout};
use super::{CheckoutMutation, MUTATION_BODY_LIMIT, checkout_mutation, require_owned};

/// A refusal from the checkout service, before transport-specific rendering.
#[derive(Debug)]
pub enum CheckoutMutationError {
    ProjectNotFound,
    InvalidRoot(String),
    Conflict(&'static str, String),
    Database(TransactionError),
    Internal(String),
}

impl From<TransactionError> for CheckoutMutationError {
    fn from(error: TransactionError) -> Self {
        Self::Database(error)
    }
}

impl From<CheckoutRegistrationError> for CheckoutMutationError {
    fn from(error: CheckoutRegistrationError) -> Self {
        use CheckoutRegistrationError as E;
        match error {
            E::InvalidCheckoutRoot(message) => Self::InvalidRoot(message),
            E::MissingMachineContext(message) => {
                Self::Conflict("MissingMachineContextError", message)
            }
            E::MachineOwnershipMismatch(message) => {
                Self::Conflict("MachineOwnershipMismatchError", message)
            }
            E::MarkerMismatch(message) => Self::Conflict("MarkerMismatchError", message),
            E::IsolatedAgentProjectPath(message) => {
                Self::Conflict("IsolatedAgentProjectPathError", message)
            }
            E::OverlayRejected(message) => {
                Self::Conflict("OverlayRegistrationRejectedError", message)
            }
            E::SoftDeleted(message) => Self::Conflict("SoftDeletedProjectRejectedError", message),
            E::Store(message) | E::ProjectMissingAfterUpsert(message) => Self::Internal(message),
        }
    }
}

impl CheckoutMutationError {
    pub(super) fn into_response(self) -> Response<Body> {
        let (class, kind, message) = match self {
            Self::ProjectNotFound => {
                return Refused::detail(StatusCode::NOT_FOUND, "Project not found").into_response();
            }
            Self::Database(error) => return database(error).into_response(),
            Self::Internal(message) => return Refused::Internal(message).into_response(),
            Self::InvalidRoot(message) => (
                DomainErrorClass::Validation,
                "InvalidCheckoutRootError",
                message,
            ),
            Self::Conflict(kind, message) => (DomainErrorClass::Conflict, kind, message),
        };
        let (status, body) = http::parts_with(
            &DomainError::new(class, message),
            |error| json!({"detail": {"error": kind, "message": error.message()}}),
        );
        reply(status, &body)
    }
}

pub(super) fn local_machine(
    services: &ProjectServices,
    project: &str,
    requested: Option<&str>,
) -> Result<Uuid, CheckoutMutationError> {
    let machine = services
        .hub_machine_id()
        .and_then(|machine| Uuid::parse_str(machine).ok())
        .ok_or_else(|| {
            CheckoutMutationError::Conflict(
                "MissingMachineContextError",
                "Local machine ID is unavailable".into(),
            )
        })?;
    if let Some(requested) =
        requested.filter(|requested| Some(*requested) != services.hub_machine_id())
    {
        return Err(CheckoutMutationError::Conflict(
            "MachineOwnershipMismatchError",
            format!(
                "Project_checkout {project} belongs to machine {requested}, not current machine {machine}"
            ),
        ));
    }
    Ok(machine)
}

pub(crate) async fn check_proxied(
    services: &ProjectServices,
    parts: &Parts,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    use ProxiedCheck::{Mismatch, Skipped, Verified};

    let Some(route) = checkout_mutation(parts.uri.path()) else {
        return Skipped;
    };
    if !status.is_success() || request.len() > MUTATION_BODY_LIMIT {
        return Skipped;
    }
    let Some(pool) = services.serve_pool() else {
        return Skipped;
    };
    let (path_project, rebind_machine) = match &route {
        CheckoutMutation::Init => (None, None),
        CheckoutMutation::Checkout(project, machine) => (Some(*project), machine.as_deref()),
        CheckoutMutation::MissingProject => return Mismatch("project ID in path".into()),
    };
    let Ok(machine) = local_machine(services, parts.uri.path(), rebind_machine) else {
        return Skipped;
    };
    if require_owned(pool, parts, None, services.hub_machine_id())
        .await
        .is_err()
    {
        return Skipped;
    }
    let is_init = path_project.is_none();
    let rebind = rebind_machine.is_some();
    if status != StatusCode::OK && (status != StatusCode::CREATED || is_init || rebind) {
        return Mismatch("checkout response status".into());
    }
    let field = if is_init { "path" } else { "root_path" };
    let Ok([requested]) = parse_fields(&parts.headers, request, [field]) else {
        return Mismatch("checkout request path".into());
    };
    let Ok(answer) = serde_json::from_slice::<Value>(response) else {
        return Mismatch("/checkout".into());
    };
    let Some(project) = path_project.or_else(|| json_uuid(&answer["id"])) else {
        return Mismatch("/id".into());
    };
    let checkout = &answer["checkout"];
    if json_uuid(&checkout["machine_id"]) != Some(machine) {
        return Mismatch("/checkout/machine_id".into());
    }
    let Some(root) = checkout["root_path"]
        .as_str()
        .filter(|path| Path::new(path).is_absolute())
    else {
        return Mismatch("/checkout/root_path".into());
    };
    let Ok(connection) = pool.get().await else {
        return Skipped;
    };
    let row = connection
        .query_opt(
            "SELECT c.root_path FROM project_checkouts c JOIN projects p ON p.id = c.project_id
         WHERE c.machine_id = $1 AND c.project_id = $2 AND ($3 OR p.deleted_at IS NULL)",
            &[&machine, &project, &rebind],
        )
        .await;
    drop(connection);
    match row {
        Ok(Some(row)) => match row.try_get::<_, &str>(0) {
            Ok(stored) if stored == root => {}
            Ok(_) => return Mismatch("/checkout/root_path".into()),
            Err(_) => return Skipped,
        },
        Ok(None) => return Mismatch("checkout row missing".into()),
        Err(_) => return Skipped,
    }

    if requested == root {
        return Verified;
    }
    // A successful init can select a marker above the requested directory.
    // Resolve aliases only after the response agrees with the stored checkout.
    let selected = if is_init {
        #[cfg(unix)]
        {
            super::initialize::selected_root(requested).await
        }
        #[cfg(not(unix))]
        return Skipped;
    } else {
        let context = context(services, parts, machine);
        validate_checkout_root(pool, &context, machine, &requested, &project.to_string())
            .await
            .map_err(CheckoutMutationError::from)
    };
    match selected {
        Ok(path) if path == Path::new(root) => Verified,
        Ok(_) => Mismatch("/checkout/root_path".into()),
        Err(_) => Skipped,
    }
}

fn json_uuid(value: &Value) -> Option<Uuid> {
    Uuid::parse_str(value.as_str()?).ok()
}

pub(super) fn context<'a>(
    services: &'a ProjectServices,
    parts: &Parts,
    machine: Uuid,
) -> RegistrationContext<'a> {
    let local_session_id = match of(parts) {
        Admission::Admitted(Caller::Agent(claims)) => Uuid::parse_str(&claims.session_id).ok(),
        _ => None,
    };
    RegistrationContext {
        local_machine_id: Some(machine),
        local_session_id,
        gobby_home: services.home(),
    }
}

pub(super) fn sentinel(project: Uuid) -> Result<(), CheckoutMutationError> {
    if CHECKOUT_FREE.contains(&project.to_string().as_str()) {
        return Err(CheckoutMutationError::Conflict(
            "CheckoutSentinelRejectedError",
            format!("checkout-free sentinel project {project} cannot own a checkout"),
        ));
    }
    Ok(())
}

pub(super) async fn project_deleted(
    pool: &Pool,
    project: Uuid,
) -> Result<bool, CheckoutMutationError> {
    let client = pool.get().await.map_err(TransactionError::from)?;
    let row = client
        .query_opt(
            "SELECT deleted_at IS NOT NULL FROM projects WHERE id = $1",
            &[&project],
        )
        .await
        .map_err(TransactionError::from)?
        .ok_or(CheckoutMutationError::ProjectNotFound)?;
    row.try_get(0)
        .map_err(TransactionError::from)
        .map_err(Into::into)
}

fn deleted(project: Uuid) -> CheckoutMutationError {
    CheckoutMutationError::Conflict(
        "SoftDeletedProjectRejectedError",
        format!("project {project} is soft-deleted; HTTP register does not restore"),
    )
}

pub(super) async fn write(
    tx: &Transaction<'_>,
    machine: Uuid,
    project: Uuid,
    root: &str,
    rebind: bool,
) -> Result<bool, CheckoutMutationError> {
    let root_taken = || {
        CheckoutMutationError::Conflict(
            "CheckoutRootTakenError",
            format!("root {root} is already owned on machine {machine}"),
        )
    };
    let outcome = write_checkout(tx, machine, project, root, rebind).await.map_err(|error| {
        if matches!(&error, TransactionError::Server(cause) if cause.as_db_error().and_then(|error| error.constraint()) == Some("project_checkouts_machine_id_root_path_key")) {
            root_taken()
        } else {
            error.into()
        }
    })?;
    match outcome {
        CheckoutWrite::Inserted => Ok(true),
        CheckoutWrite::Existing | CheckoutWrite::Rebound => Ok(false),
        CheckoutWrite::RootTaken => Err(root_taken()),
        CheckoutWrite::OtherRoot(existing) => Err(CheckoutMutationError::Conflict(
            "CheckoutConflictError",
            format!("checkout for machine {machine} project {project} is already {existing}"),
        )),
        CheckoutWrite::Overlay => Err(CheckoutRegistrationError::OverlayRejected(format!(
            "root {root} is a registered overlay on machine {machine}"
        ))
        .into()),
    }
}

async fn write_existing(
    pool: &Pool,
    machine: Uuid,
    project: Uuid,
    root: &str,
    rebind: bool,
) -> Result<bool, CheckoutMutationError> {
    pool.transaction(None, async |tx| {
        let row = tx
            .query_opt(
                "SELECT deleted_at IS NOT NULL FROM projects WHERE id = $1 FOR UPDATE",
                &[&project],
            )
            .await?
            .ok_or(CheckoutMutationError::ProjectNotFound)?;
        let is_deleted = row.try_get(0).map_err(TransactionError::from)?;
        if !rebind && is_deleted {
            return Err(deleted(project));
        }
        write(tx, machine, project, root, rebind).await
    })
    .await
}

/// Registers the checkout claimed by an already authenticated node. The caller
/// supplies the admitted machine and parsed marker project ID. No hub-local path
/// lookup is applicable to that node's root.
pub async fn register_admitted_checkout(
    pool: &Pool,
    authenticated_machine: Uuid,
    project: Uuid,
    root: &str,
) -> Result<bool, CheckoutMutationError> {
    sentinel(project)?;
    if !Path::new(root).is_absolute() {
        return Err(CheckoutMutationError::InvalidRoot(
            "checkout root is not an absolute path".into(),
        ));
    }
    write_existing(pool, authenticated_machine, project, root, false).await
}

pub(super) async fn change_local(
    services: &ProjectServices,
    pool: &Arc<Pool>,
    parts: &Parts,
    project: Uuid,
    root: &str,
    rebind_machine: Option<&str>,
) -> Result<(StatusCode, Value), CheckoutMutationError> {
    let rebind = rebind_machine.is_some();
    if project_deleted(pool, project).await? && !rebind {
        return Err(deleted(project));
    }
    sentinel(project)?;
    let project_id = project.to_string();
    let machine = local_machine(services, &project_id, rebind_machine)?;
    let context = context(services, parts, machine);
    let root = validate_checkout_root(pool, &context, machine, root, &project_id).await?;
    let root = root
        .to_str()
        .ok_or_else(|| CheckoutMutationError::InvalidRoot("checkout root is not UTF-8".into()))?;
    let created = write_existing(pool, machine, project, root, rebind).await?;
    let checkout = json!({"machine_id": machine.to_string(), "root_path": root});
    let status = if rebind {
        services.checkout_event("checkout_rebound", project, &checkout);
        StatusCode::OK
    } else if created {
        services.checkout_event("checkout_registered", project, &checkout);
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, json!({"checkout": checkout})))
}
