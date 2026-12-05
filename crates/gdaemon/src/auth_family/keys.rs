//! `GET`, `POST` and `DELETE /api/auth/keys`: list, mint and revoke the caller's API keys.
//!
//! A port of `create_api_keys_router`'s management routes
//! (`src/gobby/servers/routes/api_keys.py:155-187`). The front door answers nothing on these
//! public paths, so each route resolves its own principal in `_resolve_principal`'s order
//! (`src/gobby/servers/routes/api_keys.py:67-81`): the stamped key, then any `Authorization`
//! header, then the `gobby_session` cookie read without deleting an expired row.
//!
//! No route catches a database error: Python's global handler answers it
//! (`src/gobby/servers/exception_handlers.py:74-145`), 503 for a hub pool outage and 500 for
//! anything else. With no hub database at all every route answers `require_hub_database`'s
//! 503 (`src/gobby/servers/routes/_database.py:20-26`) before its principal is read.
//!
//! No statement here has a time bound. Python's hub bounds one only under an active operation
//! deadline (`src/gobby/storage/hub/postgres_pool.py:405-425`), and no key route opens one.

use std::sync::Arc;

use anyhow::Context as _;
use axum::body::Body;
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode};
use gobby_core::admission::py_strip;
use gobby_core::api_key_format;
use gobby_core::postgres_pool::Pool;
use serde::Serialize;
use uuid::Uuid;

use super::body::{MintKeyRequest, read_request_body};
use super::sessions::AuthSessions;
use super::status::global_handler_answer;
use crate::front_door::admission::cookie::session_cookie;
use crate::front_door::admission::session_ref::python_uuid;
use crate::front_door::auth::KeyIdentity;

/// `require_hub_database`'s 503 (`src/gobby/servers/routes/_database.py:22-25`).
const NO_DATABASE_BODY: &str = r#"{"detail":"Database not available"}"#;
/// Revoke's 404 (`_NOT_FOUND`, `src/gobby/servers/routes/api_keys.py:35`).
const NOT_FOUND_BODY: &str = r#"{"ok":false,"error":"API key not found"}"#;
/// Revoke's 200 (`src/gobby/servers/routes/api_keys.py:187`).
const REVOKED_BODY: &str = r#"{"ok":true}"#;
/// Every principal refusal's message (`_AUTH_REQUIRED`, `src/gobby/servers/routes/api_keys.py:34`).
const AUTH_REQUIRED: &str = "Authentication required. Use an API key through gdaemon or log in.";
/// Mint's refusal for a machine the principal does not own
/// (`src/gobby/servers/routes/api_keys.py:164-167`).
const NOT_OWNED_BODY: &str =
    r#"{"error":"This machine is not owned by the caller","code":"machine_not_owned"}"#;

pub(super) const KEYS_PATH: &str = "/api/auth/keys";
const KEY_PATH: &str = "/api/auth/keys/{key_id}";

/// Python's `isoformat()` of a column's UTC value, rendered by the hub with six fractional
/// digits, which [`isoformat`] drops when they are all zero.
macro_rules! iso_column {
    ($column:literal) => {
        concat!(
            "to_char(",
            $column,
            " AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"')"
        )
    };
}

/// What a key route reads from one request besides its body or path.
pub struct KeyRequest<'a> {
    /// The request headers, as the front door passes them on.
    pub headers: &'a HeaderMap,
    /// The API key the front door resolved and stamped for this request, if any.
    pub stamp: Option<&'a KeyIdentity>,
}

/// The key routes over the hub's `api_keys`, `machines` and `auth_sessions`, with this
/// daemon's machine id for a cookie principal (`require_machine_id()`).
pub struct KeyRoutes {
    pool: Option<Arc<Pool>>,
    machine_id: String,
}

/// `KeyPrincipal` (`src/gobby/servers/routes/api_keys.py:38-41`).
struct Principal {
    user_id: String,
    machine_id: String,
}

/// Why no principal resolved.
enum Unresolved {
    /// `KeyPrincipalRejected(401, code, _AUTH_REQUIRED)`.
    Rejected(&'static str),
    /// The cookie lookup failed: the global handler answers.
    Failed(anyhow::Error),
}

/// `_key_summary` (`src/gobby/servers/routes/api_keys.py:97-106`), in Python's key order.
#[derive(Serialize)]
struct KeySummary {
    id: String,
    hint: Option<String>,
    label: Option<String>,
    machine_id: String,
    created_at: Option<String>,
    last_used_at: Option<String>,
    revoked_at: Option<String>,
}

#[derive(Serialize)]
struct KeyList {
    keys: Vec<KeySummary>,
}

/// `_issued_response`'s body (`src/gobby/servers/routes/api_keys.py:84-94`), in Python's key
/// order.
#[derive(Serialize)]
pub(super) struct Issued {
    key: String,
    key_id: String,
    hint: Option<String>,
    user_id: String,
    machine_id: String,
}

/// What mint did once the principal and body were accepted.
enum Minted {
    Issued(Issued),
    NotOwned,
}

impl KeyRoutes {
    /// The key routes over `pool`, or with no hub database when `pool` is `None`, naming
    /// `machine_id` as a cookie principal's machine.
    pub fn new(pool: Option<Arc<Pool>>, machine_id: String) -> Self {
        Self { pool, machine_id }
    }

    /// Answer one `GET /api/auth/keys`: the principal's keys, revoked ones included
    /// (`src/gobby/servers/routes/api_keys.py:173-177`).
    pub async fn list(&self, request: KeyRequest<'_>) -> Response<Body> {
        let Some(pool) = &self.pool else {
            return no_database();
        };
        let principal = match self.principal(pool, &request).await {
            Ok(principal) => principal,
            Err(unresolved) => return unresolved.answer("GET", KEYS_PATH),
        };
        match list_for_user(pool, &principal.user_id).await {
            Ok(body) => json_response(StatusCode::OK, body),
            Err(error) => global_handler_answer("GET", KEYS_PATH, &error),
        }
    }

    /// Answer one `POST /api/auth/keys` carrying `body`: a key on the principal's machine when
    /// its user owns that machine (`src/gobby/servers/routes/api_keys.py:155-171`).
    ///
    /// FastAPI reads and decodes the body before any dependency runs, so a read or decode
    /// failure answers first; the schema is checked only after the principal resolves.
    pub async fn mint(&self, request: KeyRequest<'_>, body: Body) -> Response<Body> {
        let read = match read_request_body(request.headers, body).await {
            Ok(read) => read,
            Err(answer) => return *answer,
        };
        let Some(pool) = &self.pool else {
            return no_database();
        };
        let principal = match self.principal(pool, &request).await {
            Ok(principal) => principal,
            Err(unresolved) => return unresolved.answer("POST", KEYS_PATH),
        };
        let model = match read.validate::<MintKeyRequest>() {
            Ok(model) => model,
            Err(answer) => return *answer,
        };
        let issued = match mint_owned(pool, &principal, &model.label).await {
            Ok(Minted::Issued(issued)) => issued_response(&issued),
            Ok(Minted::NotOwned) => {
                return json_response(StatusCode::FORBIDDEN, NOT_OWNED_BODY.to_owned());
            }
            Err(error) => Err(error),
        };
        issued.unwrap_or_else(|error| global_handler_answer("POST", KEYS_PATH, &error))
    }

    /// Answer one `DELETE /api/auth/keys/{key_id}` for the decoded path segment `key_id`:
    /// revoke it when the principal's user owns it, else 404
    /// (`src/gobby/servers/routes/api_keys.py:179-187`).
    pub async fn revoke(&self, request: KeyRequest<'_>, key_id: &str) -> Response<Body> {
        let Some(pool) = &self.pool else {
            return no_database();
        };
        let principal = match self.principal(pool, &request).await {
            Ok(principal) => principal,
            Err(unresolved) => return unresolved.answer("DELETE", KEY_PATH),
        };
        // `_uuid_or_none` (`src/gobby/storage/api_keys.py:58-62`): no statement for an id
        // that is not a UUID.
        let Some(key_id) = python_uuid(py_strip(key_id)) else {
            return json_response(StatusCode::NOT_FOUND, NOT_FOUND_BODY.to_owned());
        };
        match revoke_owned(pool, &key_id, &principal.user_id).await {
            Ok(true) => json_response(StatusCode::OK, REVOKED_BODY.to_owned()),
            Ok(false) => json_response(StatusCode::NOT_FOUND, NOT_FOUND_BODY.to_owned()),
            Err(error) => global_handler_answer("DELETE", KEY_PATH, &error),
        }
    }

    /// `_resolve_principal` (`src/gobby/servers/routes/api_keys.py:67-81`). Break-glass and
    /// capability bearers are never consulted.
    async fn principal(
        &self,
        pool: &Arc<Pool>,
        request: &KeyRequest<'_>,
    ) -> Result<Principal, Unresolved> {
        if let Some(stamp) = request.stamp {
            return Ok(Principal {
                user_id: stamp.user_id.clone(),
                machine_id: stamp.machine_id.clone(),
            });
        }
        // Python tests only that the header is present, so an empty value refuses too.
        if request.headers.contains_key(AUTHORIZATION) {
            return Err(Unresolved::Rejected("invalid_token"));
        }
        let Some(token) = session_cookie(request.headers) else {
            return Err(Unresolved::Rejected("missing_auth"));
        };
        // `session_user_id` deletes nothing, unlike status's `validate_session`.
        match AuthSessions::new(Arc::clone(pool))
            .session_user_id(&token)
            .await
        {
            Ok(Some(user_id)) => Ok(Principal {
                user_id,
                machine_id: self.machine_id.clone(),
            }),
            Ok(None) => Err(Unresolved::Rejected("session_invalid")),
            Err(error) => Err(Unresolved::Failed(error)),
        }
    }
}

impl Unresolved {
    /// `key_principal_rejected_handler`'s 401 (`src/gobby/servers/exception_handlers.py:65-72`),
    /// or the global handler's answer for a failed lookup.
    fn answer(self, method: &str, path: &str) -> Response<Body> {
        match self {
            Self::Rejected(code) => json_response(
                StatusCode::UNAUTHORIZED,
                format!(r#"{{"error":"{AUTH_REQUIRED}","code":"{code}"}}"#),
            ),
            Self::Failed(error) => global_handler_answer(method, path, &error),
        }
    }
}

/// `str(uuid.UUID(text.strip()))`, with Python's `ValueError` as an error.
pub(super) fn canonical_uuid(text: &str) -> anyhow::Result<String> {
    python_uuid(py_strip(text)).context("badly formed hexadecimal UUID string")
}

/// Python's `isoformat()` writes no fraction when the microsecond is 0.
fn isoformat(rendered: Option<String>) -> Option<String> {
    rendered.map(|text| text.replacen(".000000+", "+", 1))
}

/// `ApiKeyManager.list_for_user` (`src/gobby/storage/api_keys.py:93-98`), rendered as the
/// list's body.
async fn list_for_user(pool: &Pool, user_id: &str) -> anyhow::Result<String> {
    let user = canonical_uuid(user_id)?;
    let client = pool.get().await?;
    let rows = client
        .query(
            concat!(
                "SELECT id::text, key_hint, label, machine_id::text, ",
                iso_column!("created_at"),
                ", ",
                iso_column!("last_used_at"),
                ", ",
                iso_column!("revoked_at"),
                " FROM api_keys WHERE user_id = $1::text::uuid ORDER BY created_at, id"
            ),
            &[&user],
        )
        .await?;
    let keys = rows
        .iter()
        .map(|row| {
            Ok(KeySummary {
                id: row.try_get(0)?,
                hint: row.try_get(1)?,
                label: row.try_get(2)?,
                machine_id: row.try_get(3)?,
                created_at: isoformat(row.try_get(4)?),
                last_used_at: isoformat(row.try_get(5)?),
                revoked_at: isoformat(row.try_get(6)?),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(serde_json::to_string(&KeyList { keys })?)
}

/// Mint's `_mint` (`src/gobby/servers/routes/api_keys.py:160-169`): the machine must exist
/// and be owned by the principal's user, then `ApiKeyManager.mint`
/// (`src/gobby/storage/api_keys.py:71-91`) stores the key's hash and hint, never the key.
async fn mint_owned(pool: &Pool, principal: &Principal, label: &str) -> anyhow::Result<Minted> {
    let machine = canonical_uuid(&principal.machine_id)?;
    let client = pool.get().await?;
    if machine_owner(&client, &machine).await?.as_ref() != Some(&principal.user_id) {
        return Ok(Minted::NotOwned);
    }
    drop(client);
    mint_key(pool, &principal.user_id, &machine, label)
        .await
        .map(Minted::Issued)
}

/// The owner `LocalMachineManager.get` (`src/gobby/storage/machines.py:255-262`) reads for a
/// canonical `machine_id`, or `None` for a machine with no row.
///
/// # Errors
///
/// A statement that fails, or a row with no owner, which `Machine.from_row` refuses
/// (`src/gobby/storage/machines.py:79-81`).
pub(super) async fn machine_owner(
    client: &deadpool_postgres::Client,
    machine_id: &str,
) -> anyhow::Result<Option<String>> {
    let row = client
        .query_opt(
            "SELECT owner_user_id::text FROM machines WHERE id = $1::text::uuid",
            &[&machine_id],
        )
        .await?;
    row.map(|row| {
        row.try_get::<_, Option<String>>(0)?
            .context("Machine row is missing owner_user_id")
    })
    .transpose()
}

/// `ApiKeyManager.mint` (`src/gobby/storage/api_keys.py:71-91`) as one statement in its own
/// transaction. It stores the new key's hash and hint for `user_id` on `machine_id`.
///
/// # Errors
///
/// An id that is not a UUID, or a statement that fails.
pub(super) async fn mint_key(
    pool: &Pool,
    user_id: &str,
    machine_id: &str,
    label: &str,
) -> anyhow::Result<Issued> {
    let plaintext = api_key_format::generate();
    let id = Uuid::new_v4().to_string();
    let user = canonical_uuid(user_id)?;
    let machine = canonical_uuid(machine_id)?;
    let row = pool
        .transaction(None, async |txn| {
            txn.query_one(
                "INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label) \
                 VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4, $5, $6) \
                 RETURNING id::text, key_hint, user_id::text, machine_id::text",
                &[
                    &id,
                    &user,
                    &machine,
                    &api_key_format::hash(&plaintext),
                    &api_key_format::hint(&plaintext),
                    &label,
                ],
            )
            .await
        })
        .await?;
    Ok(Issued {
        key: plaintext,
        key_id: row.try_get(0)?,
        hint: row.try_get(1)?,
        user_id: row.try_get(2)?,
        machine_id: row.try_get(3)?,
    })
}

/// `_issued_response` (`src/gobby/servers/routes/api_keys.py:84-94`): 200 with the issued
/// body and `Cache-Control: no-store`.
///
/// # Errors
///
/// The body did not serialize.
pub(super) fn issued_response(issued: &Issued) -> anyhow::Result<Response<Body>> {
    let mut response = json_response(StatusCode::OK, serde_json::to_string(issued)?);
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// `ApiKeyManager.revoke` (`src/gobby/storage/api_keys.py:100-113`) for a canonical `key_id`:
/// whether a key of `user_id` was found. A revoked key keeps its first revocation time.
async fn revoke_owned(pool: &Pool, key_id: &str, user_id: &str) -> anyhow::Result<bool> {
    let user = canonical_uuid(user_id)?;
    let row = pool
        .transaction(None, async |txn| {
            txn.query_opt(
                "UPDATE api_keys SET revoked_at = COALESCE(revoked_at, now()) \
                 WHERE id = $1::text::uuid AND user_id = $2::text::uuid RETURNING id",
                &[&key_id, &user],
            )
            .await
        })
        .await?;
    Ok(row.is_some())
}

/// `require_hub_database`'s answer when no hub database is configured.
pub(super) fn no_database() -> Response<Body> {
    json_response(StatusCode::SERVICE_UNAVAILABLE, NO_DATABASE_BODY.to_owned())
}

pub(super) fn json_response(status: StatusCode, body: String) -> Response<Body> {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}
