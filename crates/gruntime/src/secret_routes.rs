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
//! The save body is bounded by axum's default extractor limit of 2 MiB: a larger body
//! answers 413, where Python has no bound.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, Response, StatusCode, Uri};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::route_family::ProxiedCheck;
use serde_json::{Value, json};
use tokio_postgres::Row;

use crate::RuntimeState;
use crate::config::json_response;
use crate::config_write::{self, ConfigWrite, ConfigWriteError};
use crate::prompt_variables::{BodyRefusal, Member, loads_body};
use crate::prompts::{declares_json, detail, internal, percent_decode};
use crate::secret_write::{self, CATEGORIES, SecretWriteError, normalize_secret_name};
use crate::secrets::SecretStore;
use crate::validation::candidate::{ConfigPatch, SecretUpdate, secret_name, validate_candidate};
use crate::validation::carrier;

const NAME_PREFIX: &str = "/api/config/secrets/";

/// The metadata of global secrets, as [`metadata`] reads it. Never the encrypted value.
const SELECT_GLOBAL: &str = "SELECT id::text, name, category, description, \
            to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"'), \
            to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"'), \
            project_id::text \
     FROM secrets WHERE project_id = '00000000-0000-0000-0000-000000000002'::uuid";

/// `SecretInfo.to_dict` of a global secret's row.
fn metadata(row: &Row) -> Result<Value, TransactionError> {
    // `isoformat` writes no fraction for a whole second.
    let time = |index: usize| -> Result<String, TransactionError> {
        let text: String = row.try_get(index)?;
        Ok(text.replacen(".000000+", "+", 1))
    };
    Ok(json!({
        "id": row.try_get::<_, String>(0)?,
        "name": row.try_get::<_, String>(1)?,
        "category": row.try_get::<_, Option<String>>(2)?,
        "description": row.try_get::<_, Option<String>>(3)?,
        "created_at": time(4)?,
        "updated_at": time(5)?,
        "project_id": row.try_get::<_, String>(6)?,
        "scope": "global",
    }))
}

pub(crate) async fn list(State(state): State<Arc<RuntimeState>>) -> Response<Body> {
    let pool = match state.hub() {
        Ok(pool) => pool,
        Err(error) => return internal("list secrets", &error.into()),
    };
    let listed = pool
        .transaction(None, async |tx| {
            tx.query(&format!("{SELECT_GLOBAL} ORDER BY name"), &[])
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
    })
}

pub(crate) async fn save(
    State(state): State<Arc<RuntimeState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    let parsed = if declares_json(&headers) {
        parse_save(&body)
    } else {
        Err(BodyError::Invalid)
    };
    let request = match parsed {
        Ok(request) => request,
        Err(BodyError::Unreadable) => {
            return detail(
                StatusCode::BAD_REQUEST,
                "There was an error parsing the body",
            );
        }
        Err(BodyError::Invalid) => {
            return detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid secret request");
        }
        Err(BodyError::Unencodable) => {
            return detail(StatusCode::BAD_REQUEST, "Secret text must be valid Unicode");
        }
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
    config_write::admit_secret(tx, &name).await?;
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
                name: Some(name.clone()),
                category: request.category.clone(),
                description: request.description.clone(),
            };
            (key.clone(), update)
        })
        .collect();
    if secrets.is_empty() {
        if let Some(key) = canonical_key(&name) {
            let update = SecretUpdate {
                plaintext: request.value.clone(),
                name: None,
                category: "general".to_string(),
                description: None,
            };
            let patch = secrets_patch(vec![(key.to_string(), update)]);
            validate_candidate(&patch, &snapshot.stored, BTreeMap::new(), true)?;
        }
        secret_write::set(
            tx,
            store,
            &name,
            &request.value,
            &request.category,
            request.description.as_deref(),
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
    let row = tx
        .query_opt(&format!("{SELECT_GLOBAL} AND name = $1"), &[&name])
        .await?
        .ok_or_else(|| {
            ConfigWriteError::Internal("the secret mutation did not persist".to_string())
        })?;
    Ok(metadata(&row)?)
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
            let stored = tx
                .query_opt(&format!("{SELECT_GLOBAL} AND name = $1"), &[&name])
                .await?
                .is_some();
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
    let stored = tx
        .query_opt(&format!("{SELECT_GLOBAL} AND name = $1"), &[&name])
        .await?;
    Ok(if stored.is_some() {
        Deletion::Referenced
    } else {
        Deletion::Missing
    })
}
