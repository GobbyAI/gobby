//! PUT, PATCH and soft DELETE for logical projects.

use std::collections::HashSet;
use std::convert::Infallible;
use std::future::ready;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderMap, Response, StatusCode};
use gobby_core::admission::{py_strip, scoped_get};
use gobby_core::files_home::{ReadOnlyFilesHome, RelPath};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::ProxiedCheck;
use serde_json::{Map, Value, json};
use uuid::Uuid;

#[cfg(unix)]
use super::checkouts::CheckoutMutationError;
#[cfg(unix)]
use super::metadata_lock::{LockedMetadata, unavailable};
use super::{MUTATION_BODY_LIMIT, Route, mutation_access, one, read, repository, require_owned};
use crate::attachments::database;
#[cfg(unix)]
use crate::checkout_files::CHECKOUT_FREE;
use crate::checkout_write::{parse_object, read_bounded_object, validation};
use crate::services::ProjectServices;
use crate::user_document::Refused;

type ResponseError = Box<Response<Body>>;

struct MutationError(ResponseError);

impl MutationError {
    fn into_response(self) -> ResponseError {
        self.0
    }
}

impl From<TransactionError> for MutationError {
    fn from(error: TransactionError) -> Self {
        Self(Box::new(database(error).into_response()))
    }
}

impl From<Refused> for MutationError {
    fn from(error: Refused) -> Self {
        Self(Box::new(error.into_response()))
    }
}

pub(super) struct Changes {
    // The inner Option preserves explicit SQL null separately from an omitted name.
    name: Option<Option<String>>,
    approval_rules: Option<Vec<String>>,
    validation_detection: Option<Value>,
}

impl Changes {
    pub(super) async fn read(
        headers: &HeaderMap,
        body: Body,
        limit: usize,
    ) -> Result<Self, ResponseError> {
        Self::from_fields(read_bounded_object(headers, body, limit).await?)
    }

    fn from_fields(mut fields: Map<String, Value>) -> Result<Self, ResponseError> {
        let name = match fields.remove("name") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(Value::String(name)) => Some(Some(name)),
            Some(input) => return Err(field_error("name", "string", input)),
        };
        let approval_rules = match fields.remove("approval_rules") {
            None | Some(Value::Null) => None,
            Some(Value::Array(rules)) => Some(normalize_rules(rules)?),
            Some(input) => return Err(field_error("approval_rules", "list", input)),
        };
        let validation_detection = match fields.remove("validation_detection") {
            None | Some(Value::Null) => None,
            Some(config @ Value::Object(_)) => Some(normalize_detection(config)?),
            Some(input) => return Err(field_error("validation_detection", "dictionary", input)),
        };
        Ok(Self {
            name,
            approval_rules,
            validation_detection,
        })
    }

    pub(super) const fn rename_requested(&self) -> bool {
        self.name.is_some()
    }

    const fn updates_metadata(&self) -> bool {
        self.approval_rules.is_some() || self.validation_detection.is_some()
    }
}

pub(crate) async fn check_proxied(
    services: &ProjectServices,
    parts: &Parts,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    use ProxiedCheck::{Mismatch, Skipped, Verified};

    let Some(Route::Project(project)) = Route::of(parts.uri.path()) else {
        return Skipped;
    };
    if !status.is_success() || request.len() > MUTATION_BODY_LIMIT {
        return Skipped;
    }
    let Some(project) = project else {
        return Mismatch("project ID in path".into());
    };
    let Some(pool) = services.serve_pool() else {
        return Skipped;
    };
    if require_owned(pool, parts, None, services.hub_machine_id())
        .await
        .is_err()
    {
        return Skipped;
    }
    if status != StatusCode::OK {
        return Mismatch("project update response status".into());
    }
    let Ok(changes) = parse_object(&parts.headers, request).and_then(Changes::from_fields) else {
        return Mismatch("project update request fields".into());
    };
    let Ok(answer) = serde_json::from_slice::<Value>(response) else {
        return Mismatch("project update response body".into());
    };
    let response_id = answer["id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok());
    if response_id != Some(project) {
        return Mismatch("/id".into());
    }
    let row = match one(services, pool, parts, Some(project)).await {
        Ok(row) => row,
        Err(refusal) if refusal.status() == StatusCode::NOT_FOUND => {
            return Mismatch("project row missing".into());
        }
        Err(_) => return Skipped,
    };
    if answer["name"].as_str() != Some(row.name.as_str())
        || changes
            .name
            .as_ref()
            .is_some_and(|name| name.as_deref() != Some(row.name.as_str()))
    {
        return Mismatch("/name".into());
    }
    if !changes.updates_metadata() {
        return Verified;
    }
    let Some(checkout) = row.checkout else {
        return Skipped;
    };
    // Observe the bound checkout without creating a metadata sidecar or running recovery.
    let Ok(Some(policy)) =
        tokio::task::spawn_blocking(move || read_checkout_policy(&checkout.root_path)).await
    else {
        return Skipped;
    };
    if let Some(rules) = changes.approval_rules
        && (read::approval_rules(&policy) != rules || answer["approval_rules"] != json!(rules))
    {
        return Mismatch("/approval_rules".into());
    }
    if let Some(detection) = changes.validation_detection
        && (policy.get("validation_detection") != Some(&detection)
            || answer["validation_detection"] != detection)
    {
        return Mismatch("/validation_detection".into());
    }
    Verified
}

pub(crate) async fn check_soft_delete_proxied(
    services: &ProjectServices,
    parts: &Parts,
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    use ProxiedCheck::{Mismatch, Skipped, Verified};

    let Some(Route::Project(project)) = Route::of(parts.uri.path()) else {
        return Skipped;
    };
    if !status.is_success() {
        return Skipped;
    }
    let Ok((_, pool)) = mutation_access(Some(services), parts).await else {
        return Skipped;
    };
    let Some(id) = project else {
        return Mismatch("project ID in path".into());
    };
    let Ok(project) = scoped_get(parts, || {
        ready(Ok::<_, Infallible>(Some((id, Some(id.to_string())))))
    })
    .await
    else {
        return Skipped;
    };
    // Soft delete removes the checkout rows. Read the surviving project and
    // check for leftover checkout rows only after admitting the path project.
    let state = match repository::archive_state(pool, project.into_inner()).await {
        Ok(Some(state)) => state,
        Ok(None) => return Mismatch("project tombstone missing".into()),
        Err(_) => return Skipped,
    };
    if status != StatusCode::OK {
        return Mismatch("project delete response status".into());
    }
    let Ok(answer) = serde_json::from_slice::<Value>(response) else {
        return Mismatch("project delete response body".into());
    };
    let response_id = answer["id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok());
    if response_id != Some(id) {
        return Mismatch("/id".into());
    }
    if answer["status"] != "deleted" {
        return Mismatch("/status".into());
    }
    if super::protected_project_name(&state.name) || !state.archived {
        return Mismatch("project tombstone invalid".into());
    }
    if state.has_checkouts {
        return Mismatch("project checkouts remain".into());
    }
    Verified
}

fn read_checkout_policy(root: &str) -> Option<Map<String, Value>> {
    let home = ReadOnlyFilesHome::hold_readable(std::path::Path::new(root)).ok()?;
    let path = RelPath::new(".gobby/project.json").ok()?;
    let file = home.open_read(&path).ok()?;
    let len = file.len();
    if len > MUTATION_BODY_LIMIT as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    if home.read_range(&file, 0..len, &mut bytes).ok()? != len {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn field_error(field: &str, kind: &str, input: Value) -> ResponseError {
    let (tag, message) = match kind {
        "list" => ("list_type", "Input should be a valid list"),
        "dictionary" => ("dict_type", "Input should be a valid dictionary"),
        _ => ("string_type", "Input should be a valid string"),
    };
    validation(json!([{"type": tag, "loc": ["body", field], "msg": message, "input": input}]))
}

fn normalize_rules(rules: Vec<Value>) -> Result<Vec<String>, ResponseError> {
    let mut seen = HashSet::new();
    let mut normalized = Vec::new();
    let mut errors = Vec::new();
    for (index, rule) in rules.into_iter().enumerate() {
        match rule {
            Value::String(rule) => {
                let rule = py_strip(&rule);
                if !rule.is_empty() && seen.insert(rule.to_owned()) {
                    normalized.push(rule.to_owned());
                }
            }
            input => errors.push(json!({
                "type": "string_type", "loc": ["body", "approval_rules", index],
                "msg": "Input should be a valid string", "input": input
            })),
        }
    }
    if errors.is_empty() {
        Ok(normalized)
    } else {
        Err(validation(json!(errors)))
    }
}

fn normalize_detection(value: Value) -> Result<Value, ResponseError> {
    let config: gobby_core::validation_detection::ValidationDetectionConfig =
        serde_json::from_value(value).map_err(|error| {
            Refused::detail(StatusCode::BAD_REQUEST, &error.to_string()).into_response()
        })?;
    serde_json::to_value(config)
        .map_err(|error| Box::new(Refused::Internal(error.to_string()).into_response()))
}

pub(super) fn not_found() -> Refused {
    Refused::detail(StatusCode::NOT_FOUND, "Project not found")
}

async fn lock_project(tx: &Transaction<'_>, id: Uuid) -> Result<String, MutationError> {
    let row = tx
        .query_opt(
            "SELECT name FROM projects WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
            &[&id],
        )
        .await?
        .ok_or_else(not_found)?;
    Ok(row.try_get(0).map_err(TransactionError::from)?)
}

#[cfg(unix)]
async fn lock_checkout(
    pool: &Pool,
    id: Uuid,
    machine: Option<Uuid>,
    root: Option<String>,
    write_marker: bool,
) -> Result<Option<(Uuid, String, Arc<LockedMetadata>)>, MutationError> {
    if !write_marker && (machine.is_none() || root.is_none()) {
        return Ok(None);
    }
    let conflict = |kind, detail| {
        MutationError(Box::new(
            CheckoutMutationError::Conflict(kind, detail).into_response(),
        ))
    };
    let machine = machine.ok_or_else(|| {
        conflict(
            "MissingMachineContextError",
            "this machine's id is unknown".into(),
        )
    })?;
    if CHECKOUT_FREE.contains(&id.to_string().as_str()) {
        return Err(conflict(
            "CheckoutSentinelRejectedError",
            format!("project {id} cannot have a checkout"),
        ));
    }
    let root = root.ok_or_else(|| {
        conflict(
            "CheckoutNotFoundError",
            format!("no checkout for machine {machine} project {id}"),
        )
    })?;
    let path = PathBuf::from(&root);
    let marker =
        super::update_recovery::lock_checkout(pool, id, machine, path, write_marker).await?;
    Ok(marker.map(|marker| (machine, root, Arc::new(marker))))
}

pub(super) async fn apply(
    pool: &Arc<Pool>,
    id: Uuid,
    machine: Option<Uuid>,
    root: Option<&str>,
    changes: Changes,
) -> Result<(), ResponseError> {
    if !changes.rename_requested() && !changes.updates_metadata() {
        return Ok(());
    }
    #[cfg(not(unix))]
    if changes.updates_metadata() {
        return Err(Box::new(
            Refused::detail(
                StatusCode::NOT_IMPLEMENTED,
                "Project marker writes are unavailable on this platform",
            )
            .into_response(),
        ));
    }

    // An accepted update owns its transaction through filesystem completion even if
    // the HTTP task stops waiting for the response while a blocking write is in flight.
    let pool = Arc::clone(pool);
    let root = root.map(str::to_owned);
    tokio::spawn(async move {
        apply_ordered(&pool, id, machine, root, changes)
            .await
            .map_err(MutationError::into_response)
    })
    .await
    .map_err(|error| Refused::Internal(error.to_string()).into_response())?
}

async fn apply_ordered(
    pool: &Pool,
    id: Uuid,
    machine: Option<Uuid>,
    root: Option<String>,
    changes: Changes,
) -> Result<(), MutationError> {
    // Init acquires the same sidecar before it enters a database transaction.
    #[cfg(unix)]
    let checkout = lock_checkout(pool, id, machine, root, changes.updates_metadata()).await?;
    #[cfg(not(unix))]
    let _ = (machine, root);
    #[cfg(unix)]
    let changes = Arc::new(changes);
    pool.transaction(None, async |tx| {
        lock_project(tx, id).await?;
        #[cfg(unix)]
        if let Some((machine, root, marker)) = &checkout {
            // Revalidate the admitted checkout snapshot and pin the binding through commit.
            tx.query_opt(
                "SELECT 1 FROM project_checkouts
                 WHERE project_id = $1 AND machine_id = $2 AND root_path = $3 FOR SHARE",
                &[&id, machine, root],
            )
            .await?
            .ok_or_else(unavailable)?;
            let marker = Arc::clone(marker);
            crate::user_document::blocking(move || marker.require_current()).await?;
        }
        if let Some(name) = &changes.name {
            tx.execute(
                "UPDATE projects SET name = $2, updated_at = now() WHERE id = $1",
                &[&id, name],
            )
            .await?;
        }
        // A policy refusal exits the closure as an error, rolling back the SQL update.
        #[cfg(unix)]
        if let Some((_, _, marker)) = checkout.as_ref().filter(|_| changes.updates_metadata()) {
            let marker = Arc::clone(marker);
            let changes = Arc::clone(&changes);
            crate::user_document::blocking(move || {
                marker.write(
                    changes.approval_rules.as_deref(),
                    changes.validation_detection.as_ref(),
                )
            })
            .await?;
        }
        Ok(())
    })
    .await
}

pub(super) async fn soft_delete(pool: &Pool, id: Uuid) -> Result<(), ResponseError> {
    pool.transaction(None, async |tx| {
        let name = lock_project(tx, id).await?;
        if super::protected_project_name(&name) {
            return Err(Refused::detail(
                StatusCode::FORBIDDEN,
                &format!("Cannot delete protected project '{name}'"),
            )
            .into());
        }
        super::repository::archive_project(tx, id).await?;
        Ok(())
    })
    .await
    .map_err(MutationError::into_response)
}
