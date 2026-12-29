//! Native secret routes: `GET` and `POST /api/config/secrets`, and
//! `DELETE /api/config/secrets/{name}`. The answers are Python's
//! (`src/gobby/servers/routes/configuration_secrets.py` over
//! `ConfigStore.set_named_secret` and `delete_named_secret`), and no answer or log holds a
//! secret's value.
//!
//! Two refusals of a save differ. An invalid body's 422 has a fixed text, because Python's
//! repeats the body. A value, category or description that holds a lone surrogate is a 400
//! with a fixed text.
//!
//! A save also takes an optional `project_id`, a native extension Python's route ignores. It
//! names the project whose own secret is saved. Without one, or with the global project's,
//! the save is Python's global one. Python would write the global secret for a project's
//! save, so before any forward to Python the front door runs [`screen_forward`]: only a
//! readable JSON object whose `project_id` names the global scope is forwarded, and any other
//! save gets a fixed 400.
//!
//! The save body is bounded by axum's default extractor limit of 2 MiB: a larger body
//! answers 413, where Python has no bound.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::State;
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, Response, StatusCode, Uri};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::route_family::ProxiedCheck;
use serde_json::{Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::RuntimeState;
use crate::config::json_response;
use crate::config_write::{self, ConfigWrite, ConfigWriteError};
use crate::prompt_variables::{BodyRefusal, Member, PyJson, loads_body};
use crate::prompts::{declares_json, detail, internal, percent_decode};
use crate::secret_write::{self, CATEGORIES, SecretWriteError, normalize_secret_name};
use crate::secrets::SecretStore;
use crate::validation::candidate::{ConfigPatch, SecretUpdate, secret_name, validate_candidate};
use crate::validation::carrier;

const SECRETS: &str = "/api/config/secrets";
const NAME_PREFIX: &str = "/api/config/secrets/";

/// The metadata of one project's own secrets, as [`metadata`] reads it, and of the global
/// ones for a null `$1`. Never the encrypted value.
const SELECT_SCOPE: &str = "SELECT id::text, name, category, description, \
            to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"'), \
            to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"'), \
            project_id::text \
     FROM secrets \
     WHERE project_id = COALESCE($1::uuid, '00000000-0000-0000-0000-000000000002'::uuid)";

/// `SecretInfo.to_dict` of a secret's row.
fn metadata(row: &Row) -> Result<Value, TransactionError> {
    // `isoformat` writes no fraction for a whole second.
    let time = |index: usize| -> Result<String, TransactionError> {
        let text: String = row.try_get(index)?;
        Ok(text.replacen(".000000+", "+", 1))
    };
    let project_id: String = row.try_get(6)?;
    let scope = if project_id == GLOBAL_PROJECT_ID {
        "global"
    } else {
        "project"
    };
    Ok(json!({
        "id": row.try_get::<_, String>(0)?,
        "name": row.try_get::<_, String>(1)?,
        "category": row.try_get::<_, Option<String>>(2)?,
        "description": row.try_get::<_, Option<String>>(3)?,
        "created_at": time(4)?,
        "updated_at": time(5)?,
        "project_id": project_id,
        "scope": scope,
    }))
}

/// The [`SELECT_SCOPE`] row of the secret `name`, which is normalized.
async fn stored_row(
    tx: &Transaction<'_>,
    name: &str,
    project_id: Option<Uuid>,
) -> Result<Option<Row>, TransactionError> {
    tx.query_opt(
        &format!("{SELECT_SCOPE} AND name = $2"),
        &[&project_id, &name],
    )
    .await
}

pub(crate) async fn list(State(state): State<Arc<RuntimeState>>) -> Response<Body> {
    let pool = match state.hub() {
        Ok(pool) => pool,
        Err(error) => return internal("list secrets", &error.into()),
    };
    let listed = pool
        .transaction(None, async |tx| {
            tx.query(&format!("{SELECT_SCOPE} ORDER BY name"), &[&None::<Uuid>])
                .await?
                .iter()
                .map(metadata)
                .collect::<Result<Vec<Value>, TransactionError>>()
        })
        .await;
    match listed {
        Ok(secrets) => json_response(
            StatusCode::OK,
            json!({"secrets": secrets, "categories": CATEGORIES}),
        ),
        Err(error) => internal("list secrets", &error.into()),
    }
}

/// `SaveSecretRequest`. No `Debug`: it holds plaintext.
struct SaveRequest {
    name: String,
    value: String,
    category: String,
    description: Option<String>,
    /// The project whose own secret is saved. `None` is the global scope.
    project_id: Option<Uuid>,
}

/// Why a save body is refused before anything is read or stored.
enum BodyError {
    /// FastAPI's 400 for bytes that do not decode.
    Unreadable,
    Invalid,
    /// A text to store holds a lone surrogate.
    Unencodable,
}

/// Reads the body as FastAPI reads it into the request model.
fn parse_save(body: &[u8]) -> Result<SaveRequest, BodyError> {
    let body = loads_body(body).map_err(|refusal| match refusal {
        BodyRefusal::Unreadable => BodyError::Unreadable,
        BodyRefusal::Malformed => BodyError::Invalid,
    })?;
    let text = |member: Member| match member {
        Member::Text(text) => Ok(text),
        Member::UnencodableText(_) => Err(BodyError::Unencodable),
        _ => Err(BodyError::Invalid),
    };
    Ok(SaveRequest {
        name: match body.member("name") {
            // The surrogate's replacement is no name character either, so the name is refused.
            Member::Text(name) | Member::UnencodableText(name) => name,
            _ => return Err(BodyError::Invalid),
        },
        value: text(body.member("value"))?,
        category: match body.member("category") {
            Member::Absent => "general".to_string(),
            category => text(category)?,
        },
        description: match body.member("description") {
            Member::Absent | Member::Null => None,
            description => Some(text(description)?),
        },
        project_id: save_scope(&body)?,
    })
}

/// The scope a save body's `project_id` names: `None` the global scope, `Some` a project's.
fn save_scope(body: &PyJson) -> Result<Option<Uuid>, BodyError> {
    match body.member("project_id") {
        Member::Absent | Member::Null => Ok(None),
        Member::Text(id) => {
            let id = Uuid::parse_str(&id).map_err(|_| BodyError::Invalid)?;
            Ok((id.to_string() != GLOBAL_PROJECT_ID).then_some(id))
        }
        _ => Err(BodyError::Invalid),
    }
}

/// Whether `method` on the decoded `path` is a save.
pub(crate) fn is_save_route(method: &Method, path: &str) -> bool {
    method == Method::POST && path == SECRETS
}

/// Checks a save before any forward to Python. Only a JSON object, read as `json.loads`
/// reads it, whose `project_id` names the global scope is forwarded. Any other body is
/// refused with a fixed answer that repeats nothing of it, whatever its content type: a
/// body this read cannot follow might still name a project to Python.
pub(crate) fn screen_forward(body: &[u8]) -> Option<Response<Body>> {
    let global = loads_body(body)
        .is_ok_and(|body| body.is_object() && matches!(save_scope(&body), Ok(None)));
    (!global).then(|| {
        detail(
            StatusCode::BAD_REQUEST,
            "A project-scoped secret save is served natively only",
        )
    })
}

/// The save's request, or the refusal of a body it cannot read.
fn read_save(headers: &HeaderMap, body: &[u8]) -> Result<SaveRequest, Box<Response<Body>>> {
    let parsed = if declares_json(headers) {
        parse_save(body)
    } else {
        Err(BodyError::Invalid)
    };
    parsed.map_err(|error| {
        Box::new(match error {
            BodyError::Unreadable => detail(
                StatusCode::BAD_REQUEST,
                "There was an error parsing the body",
            ),
            BodyError::Invalid => {
                detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid secret request")
            }
            BodyError::Unencodable => {
                detail(StatusCode::BAD_REQUEST, "Secret text must be valid Unicode")
            }
        })
    })
}

pub(crate) async fn save(
    State(state): State<Arc<RuntimeState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    let request = match read_save(&headers, &body) {
        Ok(request) => request,
        Err(refusal) => return *refusal,
    };
    let pool = match state.hub() {
        Ok(pool) => pool,
        Err(error) => return internal("save secret", &error.into()),
    };
    let store = SecretStore::new(pool.clone(), state.home.clone());
    // Loaded now to keep a slow key derivation out of the locks. The save tries again and
    // reports the failure.
    let _ = store.preload().await;
    let saved = pool
        .transaction(None, async |tx| set_named(tx, &store, &request).await)
        .await;
    saved_response(saved)
}

/// The answer to a save that ran.
fn saved_response(saved: Result<Value, ConfigWriteError>) -> Response<Body> {
    match saved {
        Ok(secret) => json_response(StatusCode::OK, json!({"ok": true, "secret": secret})),
        // Python's `ValueError`s.
        Err(
            ConfigWriteError::Invalid { message, .. }
            | ConfigWriteError::Secret(SecretWriteError::Invalid(message)),
        ) => detail(StatusCode::BAD_REQUEST, &message),
        Err(error @ ConfigWriteError::Ambiguous { .. }) => {
            detail(StatusCode::BAD_REQUEST, &error.to_string())
        }
        Err(error) => internal("save secret", &error.into()),
    }
}

/// `ConfigStore.set_named_secret`: the stored secret's metadata. A secret that config keys
/// reference is written as a config change of those keys, so the config revision moves.
async fn set_named(
    tx: &Transaction<'_>,
    store: &SecretStore,
    request: &SaveRequest,
) -> Result<Value, ConfigWriteError> {
    let name = normalize_secret_name(&request.name);
    match request.project_id {
        Some(project_id) => set_in_project(tx, store, &name, request, project_id).await?,
        None => set_with_config(tx, store, &name, request).await?,
    }
    let row = stored_row(tx, &name, request.project_id)
        .await?
        .ok_or_else(|| {
            ConfigWriteError::Internal("the secret mutation did not persist".to_string())
        })?;
    Ok(metadata(&row)?)
}

/// Saves one project's own secret. The config references global secrets only, so this takes
/// no config lock, moves no revision and heeds no embedding switch.
async fn set_in_project(
    tx: &Transaction<'_>,
    store: &SecretStore,
    name: &str,
    request: &SaveRequest,
    project_id: Uuid,
) -> Result<(), ConfigWriteError> {
    lock_secret_project(tx, project_id).await?;
    secret_write::set_scoped(
        tx,
        store,
        name,
        &request.value,
        &request.category,
        request.description.as_deref(),
        Some(project_id),
    )
    .await?;
    Ok(())
}

async fn lock_secret_project(
    tx: &Transaction<'_>,
    project_id: Uuid,
) -> Result<(), ConfigWriteError> {
    // The lock keeps the project from being deleted, which only sets `deleted_at`, before
    // this save commits.
    tx.query_opt(
        "SELECT 1 FROM projects WHERE id = $1 AND deleted_at IS NULL FOR SHARE",
        &[&project_id],
    )
    .await?
    .ok_or_else(|| ConfigWriteError::Invalid {
        message: "Unknown project".to_string(),
        key: None,
    })?;
    Ok(())
}

/// Saves a named secret through the config keys that reference it, or into its selected scope.
async fn set_with_config(
    tx: &Transaction<'_>,
    store: &SecretStore,
    name: &str,
    request: &SaveRequest,
) -> Result<(), ConfigWriteError> {
    config_write::admit_secret(tx, name).await?;
    if let Some(project_id) = request.project_id {
        lock_secret_project(tx, project_id).await?;
    }
    let snapshot = config_write::locked_snapshot(tx, store).await?;
    let secrets: Vec<(String, SecretUpdate)> = snapshot
        .stored
        .bindings
        .iter()
        .filter(|(_, binding)| {
            secret_write::referenced_names(&binding.reference).any(|found| found == name)
        })
        .map(|(key, _)| {
            let update = SecretUpdate {
                plaintext: request.value.clone(),
                name: Some(name.to_string()),
                category: request.category.clone(),
                description: request.description.clone(),
            };
            (key.clone(), update)
        })
        .collect();
    if secrets.is_empty() {
        if let Some(key) = canonical_key(name) {
            let update = SecretUpdate {
                plaintext: request.value.clone(),
                name: None,
                category: "general".to_string(),
                description: None,
            };
            let patch = secrets_patch(vec![(key.to_string(), update)]);
            validate_candidate(&patch, &snapshot.stored, BTreeMap::new(), true)?;
        }
        secret_write::set_scoped(
            tx,
            store,
            name,
            &request.value,
            &request.category,
            request.description.as_deref(),
            request.project_id,
        )
        .await?;
    } else {
        let write = ConfigWrite {
            patch: &secrets_patch(secrets),
            expected_revision: snapshot.revision,
            source: "user",
            allow_internal: true,
            namespace: None,
        };
        config_write::commit_in(tx, store, &write).await?;
    }
    Ok(())
}

/// Save an offline CLI secret under the same configuration lock and validation as a named save.
pub async fn save_offline_secret(
    pool: &Pool,
    store: &SecretStore,
    name: &str,
    value: String,
    category: String,
    description: Option<String>,
    project_id: Option<Uuid>,
) -> Result<(), ConfigWriteError> {
    let request = SaveRequest {
        name: secret_write::normalize_and_validate_secret_name(name)?,
        value,
        category,
        description,
        project_id,
    };
    let _ = store.preload().await;
    pool.transaction(None, async |tx| {
        set_with_config(tx, store, &request.name, &request).await
    })
    .await
}

/// The outcome of attempting an exact-scope offline CLI deletion.
pub enum OfflineSecretDeletion {
    Deleted,
    Referenced,
    Missing,
    MissingInScope,
}

/// Refuse a referenced secret and keep the reference check and deletion in one transaction.
pub async fn delete_offline_secret(
    pool: &Pool,
    name: &str,
    project_id: Option<Uuid>,
) -> Result<OfflineSecretDeletion, ConfigWriteError> {
    let name = normalize_secret_name(name);
    pool.transaction(None, async |tx| {
        config_write::admit_secret(tx, &name).await?;
        let exists = tx
            .query_opt(
                "SELECT 1 FROM secrets WHERE name = $1 AND project_id IN \
                 ($2, $3::text::uuid) LIMIT 1",
                &[&name, &project_id, &GLOBAL_PROJECT_ID],
            )
            .await?
            .is_some();
        if !exists {
            return Ok(OfflineSecretDeletion::Missing);
        }
        if secret_write::find_scoped_persisted_secret_references(tx, project_id)
            .await?
            .contains(&name)
        {
            return Ok(OfflineSecretDeletion::Referenced);
        }
        let deleted = secret_write::delete_scoped(tx, &name, project_id).await?;
        Ok(if deleted {
            OfflineSecretDeletion::Deleted
        } else {
            OfflineSecretDeletion::MissingInScope
        })
    })
    .await
}

fn secrets_patch(secrets: Vec<(String, SecretUpdate)>) -> ConfigPatch {
    ConfigPatch {
        values: Vec::new(),
        unset: BTreeSet::new(),
        secrets,
    }
}

/// The exact reference key whose canonical secret is `name`.
fn canonical_key(name: &str) -> Option<&'static str> {
    carrier()
        .specs()
        .iter()
        .filter(|spec| !spec.is_pattern() && spec.is_reference(&HashMap::new()))
        .map(|spec| spec.key())
        .find(|key| secret_name(key) == name)
}

/// The secret name a delete addresses, as sent.
fn addressed(uri: &Uri) -> String {
    percent_decode(uri.path().strip_prefix(NAME_PREFIX).unwrap_or_default())
}

/// Whether the decoded name is one path segment. Python matches its route on the decoded
/// path, so it has no route for a name with an encoded slash.
pub(crate) fn names_one_segment(parts: &Parts) -> bool {
    !addressed(&parts.uri).contains('/')
}

enum Deletion {
    Deleted,
    Referenced,
    Missing,
}

/// Whether the request is a `DELETE` of one secret.
pub(crate) fn is_deletion(parts: &Parts) -> bool {
    parts.method == Method::DELETE && parts.uri.path().starts_with(NAME_PREFIX)
}

/// Checks Python's `status` to a deletion against the state it left (5.2.4). A 200 needs no
/// global row with the normalized name, a 409 needs the row and a reference to it, and a 404
/// needs no row. Any other status, or a state that cannot be read, is not checked.
pub(crate) async fn check_deleted(
    state: &RuntimeState,
    uri: &Uri,
    status: StatusCode,
) -> ProxiedCheck {
    if ![StatusCode::OK, StatusCode::CONFLICT, StatusCode::NOT_FOUND].contains(&status) {
        return ProxiedCheck::Skipped;
    }
    let name = normalize_secret_name(&addressed(uri));
    let Ok(pool) = state.hub() else {
        return ProxiedCheck::Skipped;
    };
    let observed = pool
        .transaction(None, async |tx| {
            let stored = stored_row(tx, &name, None).await?.is_some();
            let referenced = stored
                && status == StatusCode::CONFLICT
                && secret_write::find_persisted_secret_references(tx)
                    .await?
                    .contains(&name);
            Ok::<_, ConfigWriteError>((stored, referenced))
        })
        .await;
    let Ok((stored, referenced)) = observed else {
        return ProxiedCheck::Skipped;
    };
    let consistent = match status {
        StatusCode::OK | StatusCode::NOT_FOUND => !stored,
        _ => stored && referenced,
    };
    match (consistent, status) {
        (true, _) => ProxiedCheck::Verified,
        (false, StatusCode::OK) => ProxiedCheck::Mismatch("/ok".into()),
        (false, _) => ProxiedCheck::Mismatch("/detail".into()),
    }
}

pub(crate) fn is_save(parts: &Parts) -> bool {
    is_save_route(&parts.method, parts.uri.path())
}

fn mismatch(pointer: &str) -> ProxiedCheck {
    ProxiedCheck::Mismatch(pointer.to_owned())
}

/// Checks Python's answer to a save: a 200 against the stored secret, a 400 or 422 against
/// native's answer to the same request. Any other status is not checked.
pub(crate) async fn check_saved(
    state: &RuntimeState,
    parts: &Parts,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    // Python saves the global secret whatever the project, so its answer is no measure.
    if read_save(&parts.headers, request).is_ok_and(|save| save.project_id.is_some()) {
        return ProxiedCheck::Skipped;
    }
    match status {
        StatusCode::OK => check_stored(state, parts, request, response).await,
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
            check_refused(state, parts, request, status, response).await
        }
        _ => ProxiedCheck::Skipped,
    }
}

/// The global row of the normalized name must exist under the body's `secret.id` and hold
/// the request's value. Both are read in one snapshot. A failed read is not checked.
async fn check_stored(
    state: &RuntimeState,
    parts: &Parts,
    request: &[u8],
    response: &[u8],
) -> ProxiedCheck {
    let Ok(request) = read_save(&parts.headers, request) else {
        return mismatch("/secret");
    };
    let answered = serde_json::from_slice::<Value>(response).ok();
    let Some(id) = answered
        .as_ref()
        .and_then(|body| body.pointer("/secret/id"))
        .and_then(Value::as_str)
    else {
        return mismatch("/secret");
    };
    let Ok(pool) = state.hub() else {
        return ProxiedCheck::Skipped;
    };
    let store = SecretStore::new(pool.clone(), state.home.clone());
    match store.preload().await {
        Ok(true) => {}
        // A hub with no key material stores no secret.
        Ok(false) => return mismatch("/secret"),
        Err(_) => return ProxiedCheck::Skipped,
    }
    let name = normalize_secret_name(&request.name);
    let observed = pool
        .read_snapshot(async |tx| {
            let Some(row) = stored_row(tx, &name, None).await? else {
                return Ok(None);
            };
            let stored_id: String = row.try_get(0).map_err(TransactionError::from)?;
            let value = secret_write::get(tx, &store, &name).await?;
            Ok::<_, SecretWriteError>(Some((stored_id, value)))
        })
        .await;
    match observed {
        Ok(Some((stored_id, Some(value)))) if stored_id == id && value == request.value => {
            ProxiedCheck::Verified
        }
        Ok(_) => mismatch("/secret"),
        Err(_) => ProxiedCheck::Skipped,
    }
}

/// A replayed save's answer, carried out of its transaction as the error, so that the
/// transaction always rolls back.
enum Replay {
    Answered(Result<Value, ConfigWriteError>),
    Failed,
}

impl From<TransactionError> for Replay {
    fn from(_: TransactionError) -> Self {
        Self::Failed
    }
}

/// Native must answer the same request with the same status and body. Python's refused
/// save rolled back, so native's replay sees the state Python saw.
async fn check_refused(
    state: &RuntimeState,
    parts: &Parts,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    let native = match read_save(&parts.headers, request) {
        Err(refusal) => *refusal,
        Ok(request) => match replay(state, &request).await {
            Some(answer) => answer,
            None => return ProxiedCheck::Skipped,
        },
    };
    if native.status() != status {
        return mismatch("/detail");
    }
    let Ok(body) = to_bytes(native.into_body(), usize::MAX).await else {
        return ProxiedCheck::Skipped;
    };
    match (
        serde_json::from_slice::<Value>(&body),
        serde_json::from_slice::<Value>(response),
    ) {
        (Ok(native), Ok(proxied)) if native == proxied => ProxiedCheck::Verified,
        _ => mismatch("/detail"),
    }
}

/// Runs the save in a transaction that always rolls back, so nothing it writes is kept and
/// its notification is never sent. It runs only on a hub that already holds key material,
/// so it creates none, neither in the hub nor in the home.
async fn replay(state: &RuntimeState, request: &SaveRequest) -> Option<Response<Body>> {
    let pool = state.hub().ok()?;
    let store = SecretStore::new(pool.clone(), state.home.clone());
    if !store.preload().await.ok()? {
        return None;
    }
    let replayed = pool
        .transaction(None, async |tx| {
            Err::<(), _>(Replay::Answered(set_named(tx, &store, request).await))
        })
        .await;
    match replayed {
        Err(Replay::Answered(saved)) => Some(saved_response(saved)),
        Err(Replay::Failed) | Ok(()) => None,
    }
}

pub(crate) async fn delete(State(state): State<Arc<RuntimeState>>, uri: Uri) -> Response<Body> {
    let name = addressed(&uri);
    let pool = match state.hub() {
        Ok(pool) => pool,
        Err(error) => return internal("delete secret", &error.into()),
    };
    let deletion = pool
        .transaction(None, async |tx| delete_named(tx, &name).await)
        .await;
    match deletion {
        Ok(Deletion::Deleted) => json_response(StatusCode::OK, json!({"ok": true})),
        Ok(Deletion::Referenced) => detail(
            StatusCode::CONFLICT,
            &format!("Secret '{name}' is still referenced"),
        ),
        Ok(Deletion::Missing) => {
            detail(StatusCode::NOT_FOUND, &format!("Secret '{name}' not found"))
        }
        Err(error) => internal("delete secret", &error.into()),
    }
}

/// `ConfigStore.delete_named_secret`. It reads no config but the references, so a config
/// row that a save could not read past does not stop it.
async fn delete_named(tx: &Transaction<'_>, name: &str) -> Result<Deletion, ConfigWriteError> {
    let name = normalize_secret_name(name);
    config_write::admit_secret(tx, &name).await?;
    let referenced = secret_write::find_persisted_secret_references(tx)
        .await?
        .contains(&name);
    if !referenced {
        return Ok(if secret_write::delete_global(tx, &name).await? {
            Deletion::Deleted
        } else {
            Deletion::Missing
        });
    }
    let stored = stored_row(tx, &name, None).await?;
    Ok(if stored.is_some() {
        Deletion::Referenced
    } else {
        Deletion::Missing
    })
}
